const { now } = require('../../shared/db');

function register(route, db) {
  route('GET', '/notifications', ({ user }) => [
    200,
    db.prepare('SELECT * FROM notifications WHERE user_id = ? ORDER BY id').all(user.id).map((n) => ({ ...n })),
  ]);
}
/// The background worker's step: turn published events into notifications.
function deliver(db) {
  for (const e of db.prepare('SELECT * FROM events WHERE handled = 0 ORDER BY id').all()) {
    db.prepare('INSERT INTO notifications (user_id, type, order_id, created_at) VALUES (?, ?, ?, ?)').run(e.user_id, e.type, e.order_id, now());
    db.prepare('UPDATE events SET handled = 1 WHERE id = ?').run(e.id);
  }
}
module.exports = { register, deliver };
