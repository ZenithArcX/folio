use std::net::SocketAddr;

use anyhow::Context;
use axum::{
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde_json::{json, Value};
use sqlx::sqlite::SqlitePoolOptions;

mod auth;
mod auth_routes;
mod deletes;
mod drive_sync;
mod google;
mod ingest;
mod library;
mod notes;
mod sync;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load .env (non-fatal if missing).
    let _ = dotenvy::dotenv();

    // Initialize tracing.
    tracing_subscriber::fmt().init();

    let database_url = std::env::var("DATABASE_URL")
        .unwrap_or_else(|_| "sqlite:life_sys.db?mode=rwc".to_string());

    // Connect to SQLite (file is created if missing thanks to `?mode=rwc`).
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(&database_url)
        .await
        .context("failed to connect to SQLite")?;

    // PRAGMAs.
    sqlx::query("PRAGMA journal_mode = WAL;")
        .execute(&pool)
        .await
        .context("failed to set journal_mode = WAL")?;
    sqlx::query("PRAGMA synchronous = NORMAL;")
        .execute(&pool)
        .await
        .context("failed to set synchronous = NORMAL")?;
    sqlx::query("PRAGMA foreign_keys = ON;")
        .execute(&pool)
        .await
        .context("failed to enable foreign_keys")?;

    // Run migrations (this picks up migrations/002_notes.sql automatically).
    sqlx::migrate!()
        .run(&pool)
        .await
        .context("failed to run database migrations")?;

    let app = Router::new()
        .route("/", get(index_html))
        .route("/manifest.json", get(manifest_json))
        .route("/healthz", get(healthz))
        .route("/api/log", post(ingest::post_log))
        .route("/api/sync", get(sync::get_sync))
        .route(
            "/api/wellbeing-screenshot",
            post(ingest::post_wellbeing_screenshot),
        )
        .route(
            "/api/notes",
            get(notes::get_notes).post(notes::post_notes),
        )
        .route("/api/day", get(notes::get_day))
        .route("/api/ideas", post(library::post_idea))
        .route("/api/books", post(library::post_book))
        .route("/api/logs/{id}", delete(deletes::delete_log))
        .route("/api/notes/{id}", delete(deletes::delete_note))
        .route("/api/ideas/{id}", delete(deletes::delete_idea))
        .route("/api/books/{id}", delete(deletes::delete_book))
        .route("/api/stats", get(notes::get_stats))
        .route("/api/drive/backup", post(drive_sync::backup))
        .route("/api/google/token", post(google::store_token))
        .route("/api/google/agenda", get(google::agenda))
        .route("/api/auth/google", post(auth_routes::google_signin))
        .route("/api/auth/me", get(auth_routes::me))
        .route("/api/auth/logout", post(auth_routes::logout))
        .route_layer(axum::middleware::from_fn_with_state(
            pool.clone(),
            auth::session_layer,
        ))
        .with_state(pool);

    let bind_addr = std::env::var("BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_string());
    let addr: SocketAddr = bind_addr.parse().context("invalid BIND_ADDR")?;

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind to {addr}"))?;
    tracing::info!("listening on {addr}");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("server error")?;

    Ok(())
}

async fn healthz() -> Json<Value> {
    Json(json!({ "status": "ok", "db": "wal" }))
}

/// Reads a UTF-8 asset from `static/` and serves it with `content_type`.
///
/// Paths are compile-time constants, so no user input reaches the filesystem.
async fn serve_static_file(
    path: &'static str,
    content_type: &'static str,
) -> Result<Response, (StatusCode, Json<Value>)> {
    match tokio::fs::read_to_string(path).await {
        Ok(body) => Ok(([(header::CONTENT_TYPE, content_type)], body).into_response()),
        Err(err) => {
            tracing::error!(asset = path, "failed to read static asset: {err}");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("failed to load static asset: {path}") })),
            ))
        }
    }
}

async fn index_html() -> Result<Response, (StatusCode, Json<Value>)> {
    serve_static_file("static/index.html", "text/html; charset=utf-8").await
}

async fn manifest_json() -> Result<Response, (StatusCode, Json<Value>)> {
    serve_static_file("static/manifest.json", "application/manifest+json").await
}

async fn shutdown_signal() {
    match tokio::signal::ctrl_c().await {
        Ok(()) => tracing::info!("shutdown signal received, shutting down"),
        Err(err) => tracing::error!("failed to listen for shutdown signal: {err}"),
    }
}
