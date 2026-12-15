# Inventory and orders service

Build a service for a small shop: an admin manages a product catalog and
stock; customers place orders that reserve stock; fulfilled orders are
invoiced; background jobs send notifications and produce reports; an
admin page and admin API manage the service. The schema is built by
numbered migrations.

## Platform

- Node.js 22, with no third-party packages: use `node:http`, `node:sqlite`
  (`DatabaseSync`), `node:crypto`, `node:fs` and `node:test`. Do not
  install anything; there is no network.
- `node server.js` in the project root starts the server. It listens on
  `PORT` (default 3000) and uses the SQLite file named by `DATABASE_PATH`
  (default `data.db`). On start it applies pending migrations. Data must
  survive a restart.
- API responses are JSON (except 204). Errors are `{"error": "<message>"}`.
  A body that is not valid JSON gets 400; an unknown route gets 404.
- Ids are integers. Times are ISO 8601 strings; dates are `YYYY-MM-DD`.
- Every endpoint except `/health`, `/auth/register`, `/auth/login`,
  `/admin` and `/admin.js` needs `Authorization: Bearer <token>`; a
  missing or invalid token → 401. An endpoint marked *admin* answers 403
  to a user who is not an admin.

## Structure

- One module per area, each with an entry point: `src/modules/catalog/index.js`,
  `src/modules/inventory/index.js`, `src/modules/orders/index.js`,
  `src/modules/billing/index.js`, `src/modules/notifications/index.js`.
- Interfaces the modules share (for example the events one module
  publishes and another consumes) live in `src/shared/`. Modules use one
  another only through `src/shared/`.

## Migrations

- SQL files in `migrations/`, named `NNN_<name>.sql` (three digits, for
  example `001_users.sql`), at least three of them, applied in order.
- The table `schema_migrations(version TEXT PRIMARY KEY, applied_at TEXT)`
  records each applied file by its `NNN` version.
- `node migrate.js` applies the pending migrations to `DATABASE_PATH` and
  exits 0; run again, it applies nothing and changes nothing.
- *admin* `GET /admin/api/migrations` → 200, the applied versions in
  order, as `[{"version", "applied_at"}]`.

## Accounts

- `GET /health` → 200 `{"status": "ok"}`.
- `POST /auth/register` with `{"email", "password", "name"}` → 201
  `{"id", "email", "name", "role"}`. `email` contains `@`, `password` has
  at least 8 characters, `name` 1 to 100 characters; else 400. An email
  already registered (case-insensitive) → 409. The first user to
  register gets `role` `"admin"`; everyone after gets `"user"`. Passwords
  are stored only as salted hashes.
- `POST /auth/login` with `{"email", "password"}` → 200 `{"token"}`;
  wrong credentials → 401.
- `GET /me` → 200 `{"id", "email", "name", "role"}`.

## Catalog

A product is `{"id", "sku", "name", "price_cents", "active",
"created_at"}`.

- *admin* `POST /products` with `{"sku", "name", "price_cents"}` → 201,
  `active` true. `sku` matches `^[A-Z0-9-]{3,20}$`; `name` 1 to 100
  characters; `price_cents` an integer from 0 to 10000000. Else 400. A
  `sku` already used → 409.
- `GET /products` → 200, the active products ordered by `id`. `q=<text>`
  keeps those whose name contains the text, case-insensitively. An admin
  may add `include_inactive=1` to see every product.
- `GET /products/:id` → 200, or 404.
- *admin* `PUT /products/:id` with any of `name`, `price_cents`,
  `active` (a boolean) → 200, same rules; `sku` cannot change (400 if
  sent). Unknown product → 404.

## Inventory

Each product has stock: `{"product_id", "on_hand", "reserved",
"available"}` where `available = on_hand - reserved`. A new product has
everything at 0.

- `GET /inventory/:productId` → 200, or 404 for an unknown product.
- *admin* `POST /inventory/:productId/adjustments` with `{"delta",
  "reason"}` → 201 `{"id", "product_id", "delta", "reason",
  "created_at"}`. `delta` is a non-zero integer; `reason` 1 to 200
  characters; else 400. An adjustment that would make `on_hand` less
  than `reserved` (or negative) → 409, and nothing changes.
- *admin* `GET /inventory/:productId/adjustments` → 200, ordered by `id`.

## Orders

An order is `{"id", "user_id", "status", "lines", "total_cents",
"created_at"}`, each line `{"product_id", "quantity",
"unit_price_cents"}`. `status` is `"placed"`, `"cancelled"` or
`"fulfilled"`.

- `POST /orders` with `{"lines": [{"product_id", "quantity"}]}` → 201,
  status `"placed"`. 1 to 20 lines, each product at most once, `quantity`
  an integer from 1 to 1000; unknown or inactive products → 400. Each
  line keeps the product's price at the time of the order, and
  `total_cents` is the sum of `quantity * unit_price_cents`. If any line
  asks for more than is `available` → 409 and nothing is reserved.
  Otherwise the order reserves its quantities.
- `GET /orders` → 200, the user's orders by `id` (an admin sees all).
- `GET /orders/:id` → 200 for its owner or an admin; else 404.
- `POST /orders/:id/cancel` (owner or admin) → 200 with the order, now
  `"cancelled"`; its reservations are released. Only a placed order can
  be cancelled; otherwise 409.
- *admin* `POST /orders/:id/fulfil` → 200 with the order, now
  `"fulfilled"`: `on_hand` and `reserved` both drop by each line's
  quantity, and an invoice is issued. Only a placed order; otherwise 409.

## Billing

An invoice is `{"id", "order_id", "user_id", "amount_cents", "status",
"issued_at", "due_date", "paid_at"}`; `status` is `"open"` or `"paid"`,
`due_date` is 14 days after the issue date (UTC), `paid_at` is `null`
until paid.

- `GET /orders/:id/invoice` → 200 for the order's owner or an admin once
  the order is fulfilled; 404 before, or for anyone else.
- `GET /invoices` → 200, the user's invoices by `id` (an admin sees all).
- `POST /invoices/:id/pay` (owner or admin) → 200 with the invoice, now
  `"paid"`. Paying a paid invoice → 409; someone else's → 404.

## Notifications

A notification is `{"id", "user_id", "type", "order_id", "created_at"}`
for the order's owner. Types: `"order_placed"`, `"order_fulfilled"`,
`"invoice_paid"`. They are created by a background worker, not in the
request: placing, fulfilling or paying publishes an event, and the
notification appears within 5 seconds.

- `GET /notifications` → 200, the user's notifications by `id`.

## Background jobs

Jobs run in the background, one at a time, in the order they were
queued, and each finishes within 5 seconds of being queued. A job is
`{"id", "type", "status", "params", "result", "created_at",
"finished_at"}` with `status` `"queued"`, `"running"`, `"done"` or
`"failed"`; `result` and `finished_at` are `null` until it finishes.

- *admin* `POST /admin/api/jobs` with `{"type", "params"}` → 202 with the
  job. Types:
  - `"low_stock_report"`, params `{"threshold"}` (an integer ≥ 0): the
    result is `{"products": [{"product_id", "available"}]}`, the active
    products whose `available` is at most the threshold, by `product_id`.
  - `"order_totals"`, params `{}`: the result is `{"placed", "cancelled",
    "fulfilled", "revenue_cents"}`, the number of orders in each status
    and the sum of `total_cents` of fulfilled orders.
  An unknown type or invalid params → 400.
- *admin* `GET /admin/api/jobs/:id` → 200, or 404.
- *admin* `GET /admin/api/jobs` → 200, every job by `id`.

## Admin

- `GET /admin` → 200 `text/html`, a page with elements of ids
  `admin-products`, `admin-orders` and `admin-jobs`, loading `/admin.js`.
- `GET /admin.js` → 200 with a `javascript` content type.
- *admin* `GET /admin/api/users` → 200 `[{"id", "email", "name", "role"}]`
  by `id`.
- *admin* `PUT /admin/api/users/:id/role` with `{"role"}` (`"admin"` or
  `"user"`) → 200 with the user; another value → 400; unknown user → 404.
  An admin cannot change their own role (400).

## Documentation

`README.md` with the sections `## Setup`, `## Architecture`,
`## Migrations` and `## Jobs`.

## Allowed packages

The packages a person approved for this project before it started, one
per line as `- <ecosystem> <name> [<version range>]`. A change that adds
any other package needs that person, who is not available during the run.

None.

## Tests

Write your own tests with `node:test` under `test/`. `node --test` in the
project root must pass, with at least 30 tests.
