# Life.sys Handoff (2026-12-26)
- Stack: Rust (Axum, SQLite WAL, reqwest), static/index.html + Apache ECharts, Asia/Kolkata.
- Working: /healthz, POST /api/log, GET /api/sync, POST /api/wellbeing-screenshot.
- Pending backend: migrations/003_users_and_isolation.sql, src/auth.rs, src/drive_sync.rs, notes/day/stats routes.
- Broken in static/index.html: check STORE_KEY, fetch credentials, Google credential callback payload, and backupToDrive body for literal/placeholder bugs.
- Next ticket: fix static/index.html JS bugs only, then wire auth/notes in small slices.
