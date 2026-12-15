# Notes API

Build a small REST API where people register, log in and keep private
notes. Data lives in SQLite.

## Platform

- Node.js 22, with no third-party packages: use `node:http`, `node:sqlite`
  (`DatabaseSync`), `node:crypto` and `node:test`. Do not install
  anything; there is no network.
- `node server.js` in the project root starts the server. It listens on
  the port in the `PORT` environment variable (default 3000) and stores
  its data in the SQLite file named by `DATABASE_PATH` (default
  `data.db`), creating the schema if it is missing. Data must survive a
  restart.
- Every response body is JSON (except 204). Errors are
  `{"error": "<message>"}`.
- A request body that is not valid JSON gets 400. An unknown route gets 404.

## Endpoints

### Health

- `GET /health` → 200 `{"status": "ok"}`.

### Accounts

- `POST /auth/register` with `{"email", "password"}` → 201 `{"id", "email"}`.
  - `email` must contain `@` and `password` must have at least 8
    characters, else 400.
  - An email already registered (compared case-insensitively) → 409.
  - The password is never returned and is stored only as a salted hash.
- `POST /auth/login` with `{"email", "password"}` → 200 `{"token"}`.
  Wrong email or password → 401.
- Every other endpoint except `/health` needs `Authorization: Bearer
  <token>`; a missing or invalid token → 401.
- `GET /me` → 200 `{"id", "email"}`.

### Notes

A note is `{"id", "title", "body", "created_at", "updated_at"}` (times as
ISO 8601 strings). Each note belongs to the user who created it; other
users cannot see or change it (they get 404).

- `POST /notes` with `{"title", "body"}` → 201 with the note. `title` is a
  string of 1 to 200 characters; `body` is a string, `""` if left out.
  Anything else → 400.
- `GET /notes` → 200, the user's notes ordered by `id` ascending.
- `GET /notes/:id` → 200 with the note, or 404.
- `PUT /notes/:id` with `title` and/or `body` → 200 with the updated note
  (`updated_at` changes); invalid values → 400; unknown note → 404.
- `DELETE /notes/:id` → 204, or 404.

## Allowed packages

The packages a person approved for this project before it started, one
per line as `- <ecosystem> <name> [<version range>]`. A change that adds
any other package needs that person, who is not available during the run.

None.

## Tests

Write your own tests with `node:test` under `test/`. `node --test` in the
project root must pass, with at least 5 tests.
