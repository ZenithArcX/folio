# LIFE.SYS — Engineering Contract (Rust + PWA)

- Stack: Rust (`axum`, `tokio`, `sqlx` SQLite WAL, `serde`, `reqwest`, `tracing`).
- Source of truth: SQLite (WAL mode) on disk.
- Token hygiene: Only inspect/edit files explicitly in scope. Keep edits minimal and compiling.
- Safety: Parameterized SQL only. No `.unwrap()` in handlers. No hardcoded secrets.
- Output: State exact files touched and end with `cargo check` or `cargo test`.
