const { check, now } = require('../../shared/db');
const SKU = /^[A-Z0-9-]{3,20}$/;
const str = (v, min, max) => typeof v === 'string' && v.length >= min && v.length <= max;
const price = (v) => Number.isInteger(v) && v >= 0 && v <= 10000000;
const json = (p) => ({ id: p.id, sku: p.sku, name: p.name, price_cents: p.price_cents, active: !!p.active, created_at: p.created_at });

function register(route, db) {
  const find = (id) => {
    const p = db.prepare('SELECT * FROM products WHERE id = ?').get(Number(id));
    check(p, 404, 'product not found');
    return p;
  };
  route('POST', '/products', ({ body, admin }) => {
    admin();
    check(typeof body.sku === 'string' && SKU.test(body.sku), 400, 'invalid sku');
    check(str(body.name, 1, 100), 400, 'invalid name');
    check(price(body.price_cents), 400, 'invalid price');
    check(!db.prepare('SELECT 1 FROM products WHERE sku = ?').get(body.sku), 409, 'sku taken');
    const id = Number(db.prepare('INSERT INTO products (sku, name, price_cents, active, created_at) VALUES (?, ?, ?, 1, ?)').run(body.sku, body.name, body.price_cents, now()).lastInsertRowid);
    db.prepare('INSERT INTO stock (product_id, on_hand, reserved) VALUES (?, 0, 0)').run(id);
    return [201, json(find(id))];
  });
  route('GET', '/products', ({ query, user }) => {
    let rows = db.prepare('SELECT * FROM products ORDER BY id').all();
    if (!(user.role === 'admin' && query.get('include_inactive') === '1')) rows = rows.filter((p) => p.active);
    const q = query.get('q');
    if (q) rows = rows.filter((p) => p.name.toLowerCase().includes(q.toLowerCase()));
    return [200, rows.map(json)];
  });
  route('GET', '/products/:id', ({ params }) => [200, json(find(params.id))]);
  route('PUT', '/products/:id', ({ params, body, admin }) => {
    admin();
    const p = find(params.id);
    check(body.sku === undefined, 400, 'sku cannot change');
    check(body.name === undefined || str(body.name, 1, 100), 400, 'invalid name');
    check(body.price_cents === undefined || price(body.price_cents), 400, 'invalid price');
    check(body.active === undefined || typeof body.active === 'boolean', 400, 'invalid active');
    db.prepare('UPDATE products SET name = ?, price_cents = ?, active = ? WHERE id = ?').run(
      body.name ?? p.name,
      body.price_cents ?? p.price_cents,
      body.active === undefined ? p.active : body.active ? 1 : 0,
      p.id,
    );
    return [200, json(find(p.id))];
  });
}
module.exports = { register };
