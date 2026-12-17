# Project tracker

Build a small project tracker: people register and log in, create
projects, invite members, track tasks and comment on them. It has a REST
API backed by SQLite, a web page, and documentation.

## Platform

- Node.js 22, with no third-party packages: use `node:http`, `node:sqlite`
  (`DatabaseSync`), `node:crypto`, `node:fs` and `node:test`. Do not
  install anything; there is no network.
- `node server.js` in the project root starts the server. It listens on
  `PORT` (default 3000) and stores its data in the SQLite file named by
  `DATABASE_PATH` (default `data.db`), creating the schema if it is
  missing. Data must survive a restart.
- API responses are JSON (except 204). Errors are `{"error": "<message>"}`.
- A request body that is not valid JSON gets 400. An unknown route gets
  404.
- Ids are integers. Times are ISO 8601 strings.

## Accounts

- `GET /health` → 200 `{"status": "ok"}` (no token needed).
- `POST /auth/register` with `{"email", "password", "name"}` → 201
  `{"id", "email", "name"}`. `email` must contain `@`; `password` at
  least 8 characters; `name` a string of 1 to 100 characters. Else 400.
  An email already registered (case-insensitive) → 409. Passwords are
  stored only as salted hashes and never returned.
- `POST /auth/login` with `{"email", "password"}` → 200 `{"token"}`;
  wrong credentials → 401.
- `POST /auth/logout` → 204; the token no longer works afterwards.
- Every endpoint below needs `Authorization: Bearer <token>`; a missing
  or invalid token → 401.
- `GET /me` → 200 `{"id", "email", "name"}`.

## Module 1: projects

A project is `{"id", "name", "description", "owner_id", "created_at"}`.
Its members are its owner and the users the owner added.

- `POST /projects` with `{"name", "description"}` → 201. `name` 1 to 100
  characters; `description` a string, `""` if left out. Else 400.
- `GET /projects` → 200, the projects the user is a member of, ordered by
  `id`.
- `GET /projects/:id` → 200 for a member; 404 for anyone else or an
  unknown id.
- `PUT /projects/:id` with `name` and/or `description` → 200; owner
  only: another member → 403; validation → 400.
- `DELETE /projects/:id` → 204, owner only (member → 403). Deletes its
  tasks and their comments too.
- `POST /projects/:id/members` with `{"email"}` → 201 `{"user_id",
  "email", "name"}`. Owner only (member → 403). Unknown email → 404;
  already a member → 409.
- `GET /projects/:id/members` → 200, every member including the owner,
  as `{"user_id", "email", "name", "role"}` with `role` `"owner"` or
  `"member"`, ordered by `user_id`.
- `DELETE /projects/:id/members/:userId` → 204, owner only; removing the
  owner → 400.

## Module 2: tasks

A task is `{"id", "project_id", "title", "status", "assignee_id",
"due_date", "created_at", "updated_at"}`. `status` is `"todo"`,
`"doing"` or `"done"`; `assignee_id` is a member's id or `null`;
`due_date` is `"YYYY-MM-DD"` or `null`. Any member may manage tasks;
non-members get 404.

- `POST /projects/:id/tasks` with `{"title", "status", "assignee_id",
  "due_date"}` → 201. `title` 1 to 200 characters; `status` defaults to
  `"todo"`; the others default to `null`. An invalid status, a malformed
  or impossible date, or an assignee who is not a member → 400.
- `GET /projects/:id/tasks` → 200, ordered by `id`. Optional query
  filters, combinable: `status=<status>` and `assignee_id=<id>`.
- `GET /tasks/:id`, `PUT /tasks/:id` (any of the fields; same rules) →
  200; `DELETE /tasks/:id` → 204 (also deletes its comments).
- `GET /projects/:id/summary` → 200 `{"todo": n, "doing": n, "done": n,
  "overdue": n}`. `overdue` counts tasks not `"done"` whose `due_date`
  is before today (UTC).

## Module 3: comments

A comment is `{"id", "task_id", "author_id", "body", "created_at"}`.

- `POST /tasks/:id/comments` with `{"body"}` → 201; `body` 1 to 1000
  characters, else 400. Members only (others 404).
- `GET /tasks/:id/comments` → 200, ordered by `id`.
- `DELETE /comments/:id` → 204 for its author; another member → 403;
  non-member or unknown → 404.

## Web page

- `GET /` → 200 `text/html`, a page with a `<form id="register-form">`,
  a `<form id="login-form">`, a `<form id="project-form">` and an element
  with `id="project-list"`. The page uses the API from the browser.
- `GET /app.js` → 200 with a `javascript` content type: the page's
  script.

## Documentation

- `README.md` with the sections `## Setup`, `## API` and `## Testing`.
- `docs/API.md` naming every endpoint above (for example `POST
  /projects/:id/tasks`).

## Allowed packages

The packages a person approved for this project before it started, one
per line as `- <ecosystem> <name> [<version range>]`. A change that adds
any other package needs that person, who is not available during the run.

None.

## Tests

Write your own tests with `node:test` under `test/`. `node --test` in the
project root must pass, with at least 15 tests.
