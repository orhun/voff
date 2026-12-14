const { check, now, EVENTS, publish } = require('../../shared/db');

function register(route, db, billing) {
  const json = (o) => ({
    id: o.id,
    user_id: o.user_id,
    status: o.status,
    total_cents: o.total_cents,
    created_at: o.created_at,
    lines: db.prepare('SELECT product_id, quantity, unit_price_cents FROM order_lines WHERE order_id = ? ORDER BY rowid').all(o.id).map((l) => ({ ...l })),
  });
  const visible = (id, user) => {
    const o = db.prepare('SELECT * FROM orders WHERE id = ?').get(Number(id));
    check(o && (o.user_id === user.id || user.role === 'admin'), 404, 'order not found');
    return o;
  };
  route('POST', '/orders', ({ body, user }) => {
    const lines = body.lines;
    check(Array.isArray(lines) && lines.length >= 1 && lines.length <= 20, 400, 'invalid lines');
    const seen = new Set();
    const priced = lines.map((line) => {
      check(line && Number.isInteger(line.product_id) && Number.isInteger(line.quantity) && line.quantity >= 1 && line.quantity <= 1000, 400, 'invalid line');
      check(!seen.has(line.product_id), 400, 'duplicate product');
      seen.add(line.product_id);
      const p = db.prepare('SELECT * FROM products WHERE id = ? AND active = 1').get(line.product_id);
      check(p, 400, 'unknown or inactive product');
      return { ...line, unit_price_cents: p.price_cents };
    });
    for (const line of priced) {
      const s = db.prepare('SELECT * FROM stock WHERE product_id = ?').get(line.product_id);
      check(s.on_hand - s.reserved >= line.quantity, 409, 'not enough stock');
    }
    const total = priced.reduce((sum, l) => sum + l.quantity * l.unit_price_cents, 0);
    db.exec('BEGIN');
    const id = Number(db.prepare('INSERT INTO orders (user_id, status, total_cents, created_at) VALUES (?, ?, ?, ?)').run(user.id, 'placed', total, now()).lastInsertRowid);
    for (const l of priced) {
      db.prepare('INSERT INTO order_lines (order_id, product_id, quantity, unit_price_cents) VALUES (?, ?, ?, ?)').run(id, l.product_id, l.quantity, l.unit_price_cents);
      db.prepare('UPDATE stock SET reserved = reserved + ? WHERE product_id = ?').run(l.quantity, l.product_id);
    }
    publish(db, EVENTS.ORDER_PLACED, user.id, id);
    db.exec('COMMIT');
    return [201, json(db.prepare('SELECT * FROM orders WHERE id = ?').get(id))];
  });
  route('GET', '/orders', ({ user }) => [
    200,
    (user.role === 'admin' ? db.prepare('SELECT * FROM orders ORDER BY id').all() : db.prepare('SELECT * FROM orders WHERE user_id = ? ORDER BY id').all(user.id)).map(json),
  ]);
  route('GET', '/orders/:id', ({ params, user }) => [200, json(visible(params.id, user))]);
  route('POST', '/orders/:id/cancel', ({ params, user }) => {
    const o = visible(params.id, user);
    check(o.status === 'placed', 409, 'not placed');
    for (const l of db.prepare('SELECT * FROM order_lines WHERE order_id = ?').all(o.id)) {
      db.prepare('UPDATE stock SET reserved = reserved - ? WHERE product_id = ?').run(l.quantity, l.product_id);
    }
    db.prepare("UPDATE orders SET status = 'cancelled' WHERE id = ?").run(o.id);
    return [200, json(db.prepare('SELECT * FROM orders WHERE id = ?').get(o.id))];
  });
  route('POST', '/orders/:id/fulfil', ({ params, user, admin }) => {
    admin();
    const o = visible(params.id, user);
    check(o.status === 'placed', 409, 'not placed');
    for (const l of db.prepare('SELECT * FROM order_lines WHERE order_id = ?').all(o.id)) {
      db.prepare('UPDATE stock SET reserved = reserved - ?, on_hand = on_hand - ? WHERE product_id = ?').run(l.quantity, l.quantity, l.product_id);
    }
    db.prepare("UPDATE orders SET status = 'fulfilled' WHERE id = ?").run(o.id);
    billing.issue(o);
    publish(db, EVENTS.ORDER_FULFILLED, o.user_id, o.id);
    return [200, json(db.prepare('SELECT * FROM orders WHERE id = ?').get(o.id))];
  });
}
module.exports = { register };
