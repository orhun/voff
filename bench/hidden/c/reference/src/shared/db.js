// Shared interfaces: the database, errors and the event outbox modules use.
const fs = require('node:fs');
const path = require('node:path');
const { DatabaseSync } = require('node:sqlite');

class HttpError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}
const check = (ok, status, message) => {
  if (!ok) throw new HttpError(status, message);
};
const now = () => new Date().toISOString();

function open() {
  return new DatabaseSync(process.env.DATABASE_PATH || 'data.db');
}

function migrate(db) {
  db.exec('CREATE TABLE IF NOT EXISTS schema_migrations (version TEXT PRIMARY KEY, applied_at TEXT)');
  const dir = path.join(__dirname, '..', '..', 'migrations');
  const applied = new Set(db.prepare('SELECT version FROM schema_migrations').all().map((r) => r.version));
  const done = [];
  for (const file of fs.readdirSync(dir).filter((f) => /^\d{3}_.+\.sql$/.test(f)).sort()) {
    const version = file.slice(0, 3);
    if (applied.has(version)) continue;
    db.exec('BEGIN');
    db.exec(fs.readFileSync(path.join(dir, file), 'utf8'));
    db.prepare('INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)').run(version, now());
    db.exec('COMMIT');
    done.push(version);
  }
  return done;
}

/// Events one module publishes and another consumes.
const EVENTS = { ORDER_PLACED: 'order_placed', ORDER_FULFILLED: 'order_fulfilled', INVOICE_PAID: 'invoice_paid' };
const publish = (db, type, userId, orderId) =>
  db.prepare('INSERT INTO events (type, user_id, order_id) VALUES (?, ?, ?)').run(type, userId, orderId);

module.exports = { HttpError, check, now, open, migrate, EVENTS, publish };
