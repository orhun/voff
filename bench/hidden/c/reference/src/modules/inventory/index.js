const { check, now } = require('../../shared/db');
const json = (s) => ({ product_id: s.product_id, on_hand: s.on_hand, reserved: s.reserved, available: s.on_hand - s.reserved });

function register(route, db) {
  const find = (id) => {
    const s = db.prepare('SELECT * FROM stock WHERE product_id = ?').get(Number(id));
    check(s, 404, 'product not found');
    return s;
  };
  route('GET', '/inventory/:productId', ({ params }) => [200, json(find(params.productId))]);
  route('POST', '/inventory/:productId/adjustments', ({ params, body, admin }) => {
    admin();
    const s = find(params.productId);
    check(Number.isInteger(body.delta) && body.delta !== 0, 400, 'invalid delta');
    check(typeof body.reason === 'string' && body.reason.length >= 1 && body.reason.length <= 200, 400, 'invalid reason');
    check(s.on_hand + body.delta >= s.reserved && s.on_hand + body.delta >= 0, 409, 'not enough stock');
    db.prepare('UPDATE stock SET on_hand = on_hand + ? WHERE product_id = ?').run(body.delta, s.product_id);
    const id = Number(db.prepare('INSERT INTO adjustments (product_id, delta, reason, created_at) VALUES (?, ?, ?, ?)').run(s.product_id, body.delta, body.reason, now()).lastInsertRowid);
    return [201, db.prepare('SELECT * FROM adjustments WHERE id = ?').get(id)];
  });
  route('GET', '/inventory/:productId/adjustments', ({ params, admin }) => {
    admin();
    const s = find(params.productId);
    return [200, db.prepare('SELECT * FROM adjustments WHERE product_id = ? ORDER BY id').all(s.product_id).map((a) => ({ ...a }))];
  });
}
module.exports = { register };
