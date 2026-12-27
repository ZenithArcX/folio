# Folio

Local-first personal diary, hourly logger, and memory system in ~348 KB of Rust (Axum), SQLite, and vanilla JS.

[![Rust](https://img.shields.io/badge/Rust-2021-000000?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![Axum](https://img.shields.io/badge/Axum-0.8-2E6DB4)](https://github.com/tokio-rs/axum)
[![SQLite](https://img.shields.io/badge/SQLite-WAL-003B57?logo=sqlite&logoColor=white)](https://www.sqlite.org/)
[![License](https://img.shields.io/badge/License-MIT-green)](#license)

---

## Why Folio

- **Fast by construction.** One binary, one SQLite file, one HTML page. No cold starts, no hydration, no framework runtime between you and your notes.
- **Zero `node_modules`.** No bundler, no transpiler, no lockfile the size of a phone book. The front end ships as hand-written vanilla JS inside a single document.
- **Local-first privacy.** Your diary never leaves your machine unless you explicitly export it. The database is a file you own: back it up with `cp`, inspect it with any SQLite client.

## Architecture

```
┌──────────────────────────────┐
│  static/index.html           │  vanilla JS · 4 tabs · no build step
└──────────────┬───────────────┘
               │  fetch() · HttpOnly session cookie
               ▼
┌──────────────────────────────────────────────────────────┐
│  Axum Router — src/main.rs                               │
│                                                          │
│  src/auth.rs         session middleware (HMAC + SQLite)  │
│  src/auth_routes.rs  Google sign-in · /me · logout       │
│  src/ingest.rs       hourly log · screenshot import      │
│  src/notes.rs        notes · day view · stats            │
│  src/library.rs      ideas · books                       │
│  src/sync.rs         delta sync payload                  │
│  src/deletes.rs      user-scoped deletes                 │
│  src/drive_sync.rs   Google Drive backup                 │
└──────────────┬───────────────────────────────────────────┘
               │  sqlx · WAL · foreign keys on
               ▼
┌──────────────────────────────┐
│  SQLite (life_sys.db)        │
│  migrations/*.sql            │
└──────────────────────────────┘
```

## Footprint Breakdown

| Component             | Size        | Notes                                 |
| --------------------- | ----------- | ------------------------------------- |
| `src/`                | ~132 KB     | All server logic, including tests     |
| `static/index.html`   | ~100 KB     | UI, styles, and client JS in one file |
| `migrations/`         | ~24 KB      | Versioned, forward-only schema        |
| JS dependencies       | **0 KB**    | No bundler, no package manager        |

## Features

- **Four tabs, one page** — *Home* for the hourly log, *Calendar* for backdated review, *Analytics* for streaks and aggregates, *Library* for ideas and books.
- **Dual theme** — Sepia and Dark, toggled client-side and remembered locally.
- **Persistent sessions** — signed `HttpOnly` cookies backed by a `sessions` table, so a restart does not log you out and revocation is a single `DELETE`.
- **Backdated entries** — log any hour you missed; the timestamp is data, not arrival time.
- **Inline quick-add** — capture an idea or a book without leaving the current view.
- **Google OAuth + Drive backup** — optional sign-in, with one-click export of your data to your own Drive `appDataFolder`.
- **Scoped CRUD** — every read, write, and delete filters on `user_id`; another user's row is indistinguishable from a missing one.

## Quick Start

```bash
git clone https://github.com/ZenithArcX/folio.git
cd folio
cp .env.example .env
cargo run
```

Open `http://127.0.0.1:8080`. The SQLite file and schema are created on first boot.

```bash
cargo build --release   # optimized binary in target/release/
```

| Variable            | Required | Purpose                                                          |
| ------------------- | -------- | ---------------------------------------------------------------- |
| `DATABASE_URL`      | no       | SQLite DSN; defaults to a local file opened with `?mode=rwc`      |
| `BIND_ADDR`         | no       | Listen address; defaults to `127.0.0.1:8080`                      |
| `SESSION_SECRET`    | prod     | Enables signed sessions; blank means single-user mode             |
| `GEMINI_API_KEY`    | optional | AI-assisted ingestion                                            |
| `GOOGLE_CLIENT_ID`  | optional | Enables Google sign-in (audience check on the `id_token`)         |
| `APP_ENV` / `HTTPS` | optional | Marks the session cookie `Secure` in production                  |

## API Endpoints

Every `/api/*` route runs behind the session middleware and is scoped to the authenticated `user_id`.

| Method   | Path                        | Purpose                                   |
| -------- | --------------------------- | ----------------------------------------- |
| `POST`   | `/api/log`                  | Submit an hourly log entry                |
| `POST`   | `/api/wellbeing-screenshot` | Import Digital Wellbeing data             |
| `GET`    | `/api/sync`                 | Delta sync (`since`, `log_date`)          |
| `GET`    | `/api/notes`                | List notes                                |
| `POST`   | `/api/notes`                | Create or update a note                   |
| `GET`    | `/api/day`                  | Single-day aggregate                      |
| `GET`    | `/api/stats`                | Analytics totals and streaks              |
| `POST`   | `/api/ideas`                | Add a library idea                        |
| `POST`   | `/api/books`                | Add a library book                        |
| `DELETE` | `/api/logs/{id}`            | Delete an hourly log                      |
| `DELETE` | `/api/notes/{id}`           | Delete a note                             |
| `DELETE` | `/api/ideas/{id}`           | Delete an idea                            |
| `DELETE` | `/api/books/{id}`           | Delete a book                             |
| `POST`   | `/api/drive/backup`         | Upload a snapshot to Drive `appDataFolder`|
| `POST`   | `/api/google/token`         | Store a Google access token               |
| `GET`    | `/api/google/agenda`        | Read upcoming calendar agenda             |
| `POST`   | `/api/auth/google`          | Verify an `id_token`, start a session     |
| `GET`    | `/api/auth/me`              | Current session identity                  |
| `POST`   | `/api/auth/logout`          | Clear the session cookie                  |
| `GET`    | `/healthz`                  | Liveness probe                            |

## Security

- `.env`, SQLite database files, and stored OAuth tokens are excluded via `.gitignore`, so secrets never enter history.
- Session cookies are `HttpOnly` and `SameSite=Lax`, gain `Secure` in production, and are verified with HMAC-SHA256 before SQLite is consulted.
- `SESSION_SECRET` unset means single-user development mode; set it before exposing the service to anything but `localhost`.

## License

MIT
