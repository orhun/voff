// Hidden acceptance tests for tier C (bench/specs/c/spec.md): the API.
import { test, before, after, describe } from 'node:test';
import assert from 'node:assert/strict';
import { startServer, tempDatabase, call, email, user } from '../lib.mjs';

const db = tempDatabase();
let server;
let base;
let admin;
let alice;
let bob;

const named = (prefix) => user(base, prefix, { name: `${prefix} person` });
const as = (who) => ({
  get: (path) => call(base, 'GET', path, { token: who.token }),
  post: (path, body) => call(base, 'POST', path, { token: who.token, body }),
  put: (path, body) => call(base, 'PUT', path, { token: who.token, body }),
});
let skuCounter = 0;
const sku = () => `SKU-${process.pid % 10000}-${++skuCounter}`;
async function product(fields = {}) {
  const r = await as(admin).post('/products', { sku: sku(), name: 'Widget', price_cents: 250, ...fields });
  assert.equal(r.status, 201, r.text);
  return r.json;
}
async function stocked(quantity, fields) {
  const made = await product(fields);
  if (quantity) {
    const r = await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: quantity, reason: 'initial' });
    assert.equal(r.status, 201, r.text);
  }
  return made;
}
async function order(who, lines) {
  const r = await as(who).post('/orders', { lines });
  assert.equal(r.status, 201, r.text);
  return r.json;
}
async function eventually(check, timeoutMs = 6000) {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    last = await check();
    if (last) return last;
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  return last;
}
const stock = async (id) => (await as(admin).get(`/inventory/${id}`)).json;
const isoDate = (date) => date.toISOString().slice(0, 10);

before(async () => {
  server = await startServer({ databasePath: db.path });
  base = server.base;
  admin = await named('admin');
  alice = await named('alice');
  bob = await named('bob');
});

after(async () => {
  await server?.stop();
  db.remove();
});

describe('accounts', () => {
  test('health', async () => {
    const r = await call(base, 'GET', '/health');
    assert.equal(r.status, 200);
    assert.deepEqual(r.json, { status: 'ok' });
  });
  test('the first user is an admin', async () => {
    const r = await as(admin).get('/me');
    assert.equal(r.json.role, 'admin');
  });
  test('later users are users', async () => {
    const r = await as(alice).get('/me');
    assert.equal(r.json.role, 'user');
  });
  test('register returns id, email, name and role', async () => {
    const address = email('reg');
    const r = await call(base, 'POST', '/auth/register', { body: { email: address, password: 'longenough', name: 'R' } });
    assert.equal(r.status, 201);
    assert.deepEqual([r.json.email, r.json.name, r.json.role], [address, 'R', 'user']);
    assert.ok(Number.isInteger(r.json.id));
    assert.ok(!r.text.includes('longenough'));
  });
  for (const [label, body] of [
    ['an email without @', { email: 'none', password: 'longenough', name: 'N' }],
    ['a short password', { email: 'a@b.c', password: 'short', name: 'N' }],
    ['a missing name', { email: 'b@b.c', password: 'longenough' }],
    ['a name over 100 characters', { email: 'c@b.c', password: 'longenough', name: 'n'.repeat(101) }],
  ]) {
    test(`register rejects ${label}`, async () => {
      assert.equal((await call(base, 'POST', '/auth/register', { body })).status, 400);
    });
  }
  test('a duplicate email is 409', async () => {
    const r = await call(base, 'POST', '/auth/register', { body: { email: alice.email.toUpperCase(), password: 'longenough', name: 'A' } });
    assert.equal(r.status, 409);
  });
  test('a wrong password is 401', async () => {
    assert.equal((await call(base, 'POST', '/auth/login', { body: { email: alice.email, password: 'nope nope' } })).status, 401);
  });
  test('me returns the user', async () => {
    const r = await as(alice).get('/me');
    assert.deepEqual([r.json.id, r.json.email, r.json.name], [alice.id, alice.email, 'alice person']);
  });
  test('no token is 401', async () => {
    assert.equal((await call(base, 'GET', '/products')).status, 401);
  });
  test('an invalid token is 401', async () => {
    assert.equal((await call(base, 'GET', '/orders', { token: 'bad' })).status, 401);
  });
  test('malformed JSON is 400', async () => {
    assert.equal((await call(base, 'POST', '/orders', { token: alice.token, raw: '{' })).status, 400);
  });
  test('an unknown route is 404', async () => {
    assert.equal((await as(alice).get('/nowhere')).status, 404);
  });
});

describe('catalog', () => {
  test('an admin creates a product', async () => {
    const code = sku();
    const r = await as(admin).post('/products', { sku: code, name: 'Lamp', price_cents: 1999 });
    assert.equal(r.status, 201);
    assert.deepEqual([r.json.sku, r.json.name, r.json.price_cents, r.json.active], [code, 'Lamp', 1999, true]);
    assert.ok(Number.isInteger(r.json.id));
    assert.ok(!Number.isNaN(Date.parse(r.json.created_at)));
  });
  test('a price of 0 is allowed', async () => {
    assert.equal((await as(admin).post('/products', { sku: sku(), name: 'Free', price_cents: 0 })).status, 201);
  });
  test('a price of 10000000 is allowed', async () => {
    assert.equal((await as(admin).post('/products', { sku: sku(), name: 'Dear', price_cents: 10000000 })).status, 201);
  });
  for (const [label, fields] of [
    ['a lowercase sku', { sku: 'abc-1' }],
    ['a two-character sku', { sku: 'AB' }],
    ['a 21-character sku', { sku: 'A'.repeat(21) }],
    ['a sku with a space', { sku: 'AB C' }],
    ['a sku with an underscore', { sku: 'AB_C' }],
    ['a missing sku', { sku: undefined }],
    ['an empty name', { name: '' }],
    ['a name over 100 characters', { name: 'n'.repeat(101) }],
    ['a missing name', { name: undefined }],
    ['a negative price', { price_cents: -1 }],
    ['a fractional price', { price_cents: 1.5 }],
    ['a price as a string', { price_cents: '100' }],
    ['a price over 10000000', { price_cents: 10000001 }],
  ]) {
    test(`create rejects ${label}`, async () => {
      const body = { sku: sku(), name: 'Valid', price_cents: 100, ...fields };
      for (const key of Object.keys(body)) if (body[key] === undefined) delete body[key];
      assert.equal((await as(admin).post('/products', body)).status, 400);
    });
  }
  test('a used sku is 409', async () => {
    const made = await product();
    assert.equal((await as(admin).post('/products', { sku: made.sku, name: 'Again', price_cents: 1 })).status, 409);
  });
  test('a user cannot create products', async () => {
    assert.equal((await as(alice).post('/products', { sku: sku(), name: 'X', price_cents: 1 })).status, 403);
  });
  test('anyone signed in lists active products by id', async () => {
    const r = await as(alice).get('/products');
    assert.equal(r.status, 200);
    const ids = r.json.map((p) => p.id);
    assert.deepEqual(ids, [...ids].sort((a, b) => a - b));
    assert.ok(r.json.every((p) => p.active === true));
  });
  test('q filters by name, case-insensitively', async () => {
    const made = await product({ name: 'Zebra Mug' });
    await product({ name: 'Plain' });
    const r = await as(alice).get('/products?q=zebra');
    assert.deepEqual(r.json.map((p) => p.id), [made.id]);
  });
  test('read a product', async () => {
    const made = await product({ name: 'Readable' });
    const r = await as(bob).get(`/products/${made.id}`);
    assert.equal(r.status, 200);
    assert.equal(r.json.name, 'Readable');
  });
  test('an unknown product is 404', async () => {
    assert.equal((await as(bob).get('/products/999999')).status, 404);
  });
  test('an admin updates name and price', async () => {
    const made = await product();
    const r = await as(admin).put(`/products/${made.id}`, { name: 'Renamed', price_cents: 999 });
    assert.equal(r.status, 200);
    assert.deepEqual([r.json.name, r.json.price_cents, r.json.sku], ['Renamed', 999, made.sku]);
  });
  test('a deactivated product leaves the list', async () => {
    const made = await product({ name: 'Retired' });
    const r = await as(admin).put(`/products/${made.id}`, { active: false });
    assert.equal(r.status, 200);
    assert.equal(r.json.active, false);
    const list = await as(alice).get('/products');
    assert.ok(!list.json.some((p) => p.id === made.id));
  });
  test('an admin sees inactive products with include_inactive=1', async () => {
    const made = await product();
    await as(admin).put(`/products/${made.id}`, { active: false });
    const list = await as(admin).get('/products?include_inactive=1');
    assert.ok(list.json.some((p) => p.id === made.id));
  });
  test('include_inactive does nothing for a user', async () => {
    const made = await product();
    await as(admin).put(`/products/${made.id}`, { active: false });
    const list = await as(alice).get('/products?include_inactive=1');
    assert.ok(!list.json.some((p) => p.id === made.id));
  });
  for (const [label, body] of [
    ['an empty name', { name: '' }],
    ['a negative price', { price_cents: -5 }],
    ['a non-boolean active', { active: 'yes' }],
    ['a changed sku', { sku: 'NEW-SKU' }],
  ]) {
    test(`update rejects ${label}`, async () => {
      const made = await product();
      assert.equal((await as(admin).put(`/products/${made.id}`, body)).status, 400);
    });
  }
  test('a user cannot update products', async () => {
    const made = await product();
    assert.equal((await as(alice).put(`/products/${made.id}`, { name: 'Mine' })).status, 403);
  });
  test('updating an unknown product is 404', async () => {
    assert.equal((await as(admin).put('/products/999999', { name: 'X' })).status, 404);
  });
});

describe('inventory', () => {
  test('a new product has no stock', async () => {
    const made = await product();
    const r = await as(alice).get(`/inventory/${made.id}`);
    assert.equal(r.status, 200);
    assert.deepEqual(r.json, { product_id: made.id, on_hand: 0, reserved: 0, available: 0 });
  });
  test('an unknown product has no inventory', async () => {
    assert.equal((await as(alice).get('/inventory/999999')).status, 404);
  });
  test('an adjustment adds stock', async () => {
    const made = await product();
    const r = await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: 10, reason: 'delivery' });
    assert.equal(r.status, 201);
    assert.deepEqual([r.json.product_id, r.json.delta, r.json.reason], [made.id, 10, 'delivery']);
    assert.ok(Number.isInteger(r.json.id));
    assert.deepEqual(await stock(made.id), { product_id: made.id, on_hand: 10, reserved: 0, available: 10 });
  });
  test('a negative adjustment removes stock', async () => {
    const made = await stocked(10);
    assert.equal((await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: -4, reason: 'damaged' })).status, 201);
    assert.equal((await stock(made.id)).on_hand, 6);
  });
  test('stock cannot go negative', async () => {
    const made = await stocked(3);
    assert.equal((await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: -4, reason: 'x' })).status, 409);
    assert.equal((await stock(made.id)).on_hand, 3);
  });
  test('stock cannot drop below what is reserved', async () => {
    const made = await stocked(5);
    await order(alice, [{ product_id: made.id, quantity: 4 }]);
    assert.equal((await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: -2, reason: 'x' })).status, 409);
    assert.deepEqual(await stock(made.id), { product_id: made.id, on_hand: 5, reserved: 4, available: 1 });
  });
  for (const [label, body] of [
    ['a zero delta', { delta: 0, reason: 'r' }],
    ['a fractional delta', { delta: 1.5, reason: 'r' }],
    ['a delta as a string', { delta: '3', reason: 'r' }],
    ['a missing delta', { reason: 'r' }],
    ['an empty reason', { delta: 1, reason: '' }],
    ['a reason over 200 characters', { delta: 1, reason: 'r'.repeat(201) }],
    ['a missing reason', { delta: 1 }],
  ]) {
    test(`an adjustment with ${label} is 400`, async () => {
      const made = await product();
      assert.equal((await as(admin).post(`/inventory/${made.id}/adjustments`, body)).status, 400);
    });
  }
  test('a user cannot adjust stock', async () => {
    const made = await product();
    assert.equal((await as(alice).post(`/inventory/${made.id}/adjustments`, { delta: 1, reason: 'r' })).status, 403);
  });
  test('adjusting an unknown product is 404', async () => {
    assert.equal((await as(admin).post('/inventory/999999/adjustments', { delta: 1, reason: 'r' })).status, 404);
  });
  test('adjustments are listed by id', async () => {
    const made = await stocked(5);
    await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: -1, reason: 'second' });
    const r = await as(admin).get(`/inventory/${made.id}/adjustments`);
    assert.equal(r.status, 200);
    assert.deepEqual(r.json.map((a) => [a.delta, a.reason]), [
      [5, 'initial'],
      [-1, 'second'],
    ]);
  });
  test('a user cannot list adjustments', async () => {
    const made = await product();
    assert.equal((await as(alice).get(`/inventory/${made.id}/adjustments`)).status, 403);
  });
});

describe('orders', () => {
  test('place an order', async () => {
    const a = await stocked(10, { price_cents: 300 });
    const b = await stocked(10, { price_cents: 125 });
    const r = await as(alice).post('/orders', {
      lines: [
        { product_id: a.id, quantity: 2 },
        { product_id: b.id, quantity: 4 },
      ],
    });
    assert.equal(r.status, 201);
    assert.deepEqual([r.json.user_id, r.json.status, r.json.total_cents], [alice.id, 'placed', 1100]);
    assert.deepEqual(
      r.json.lines.map((l) => [l.product_id, l.quantity, l.unit_price_cents]),
      [
        [a.id, 2, 300],
        [b.id, 4, 125],
      ],
    );
    assert.ok(!Number.isNaN(Date.parse(r.json.created_at)));
  });
  test('placing reserves stock', async () => {
    const made = await stocked(10);
    await order(alice, [{ product_id: made.id, quantity: 3 }]);
    assert.deepEqual(await stock(made.id), { product_id: made.id, on_hand: 10, reserved: 3, available: 7 });
  });
  test('an order may take everything available', async () => {
    const made = await stocked(4);
    await order(alice, [{ product_id: made.id, quantity: 4 }]);
    assert.equal((await stock(made.id)).available, 0);
  });
  test('more than available is 409', async () => {
    const made = await stocked(2);
    assert.equal((await as(alice).post('/orders', { lines: [{ product_id: made.id, quantity: 3 }] })).status, 409);
  });
  test('a refused order reserves nothing', async () => {
    const a = await stocked(5);
    const b = await stocked(1);
    const r = await as(alice).post('/orders', {
      lines: [
        { product_id: a.id, quantity: 2 },
        { product_id: b.id, quantity: 2 },
      ],
    });
    assert.equal(r.status, 409);
    assert.equal((await stock(a.id)).reserved, 0);
    assert.equal((await stock(b.id)).reserved, 0);
  });
  test('reservations add up across orders', async () => {
    const made = await stocked(5);
    await order(alice, [{ product_id: made.id, quantity: 3 }]);
    assert.equal((await as(bob).post('/orders', { lines: [{ product_id: made.id, quantity: 3 }] })).status, 409);
    await order(bob, [{ product_id: made.id, quantity: 2 }]);
    assert.equal((await stock(made.id)).available, 0);
  });
  test('an order keeps the price at the time', async () => {
    const made = await stocked(5, { price_cents: 100 });
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    await as(admin).put(`/products/${made.id}`, { price_cents: 500 });
    const r = await as(alice).get(`/orders/${placed.id}`);
    assert.deepEqual([r.json.total_cents, r.json.lines[0].unit_price_cents], [100, 100]);
  });
  const lineCases = [
    ['no lines', () => ({ lines: [] })],
    ['a missing lines field', () => ({})],
    ['21 lines', (p) => ({ lines: Array.from({ length: 21 }, () => ({ product_id: p.id, quantity: 1 })) })],
    ['a quantity of 0', (p) => ({ lines: [{ product_id: p.id, quantity: 0 }] })],
    ['a negative quantity', (p) => ({ lines: [{ product_id: p.id, quantity: -1 }] })],
    ['a fractional quantity', (p) => ({ lines: [{ product_id: p.id, quantity: 1.5 }] })],
    ['a quantity over 1000', (p) => ({ lines: [{ product_id: p.id, quantity: 1001 }] })],
    ['a missing product id', () => ({ lines: [{ quantity: 1 }] })],
    ['an unknown product', () => ({ lines: [{ product_id: 999999, quantity: 1 }] })],
    [
      'the same product twice',
      (p) => ({
        lines: [
          { product_id: p.id, quantity: 1 },
          { product_id: p.id, quantity: 1 },
        ],
      }),
    ],
  ];
  for (const [label, build] of lineCases) {
    test(`an order with ${label} is 400`, async () => {
      const made = await stocked(100);
      assert.equal((await as(alice).post('/orders', build(made))).status, 400);
    });
  }
  test('an inactive product cannot be ordered', async () => {
    const made = await stocked(5);
    await as(admin).put(`/products/${made.id}`, { active: false });
    assert.equal((await as(alice).post('/orders', { lines: [{ product_id: made.id, quantity: 1 }] })).status, 400);
  });
  test('20 lines are allowed', async () => {
    const products = [];
    for (let i = 0; i < 20; i += 1) products.push(await stocked(1, { price_cents: 1 }));
    const r = await as(alice).post('/orders', { lines: products.map((p) => ({ product_id: p.id, quantity: 1 })) });
    assert.equal(r.status, 201);
    assert.equal(r.json.total_cents, 20);
  });
  test('a user lists only their orders, by id', async () => {
    const made = await stocked(10);
    const mine = await order(bob, [{ product_id: made.id, quantity: 1 }]);
    await order(alice, [{ product_id: made.id, quantity: 1 }]);
    const r = await as(bob).get('/orders');
    assert.equal(r.status, 200);
    assert.ok(r.json.every((o) => o.user_id === bob.id));
    assert.ok(r.json.some((o) => o.id === mine.id));
    const ids = r.json.map((o) => o.id);
    assert.deepEqual(ids, [...ids].sort((a, b) => a - b));
  });
  test('an admin lists every order', async () => {
    const r = await as(admin).get('/orders');
    const owners = new Set(r.json.map((o) => o.user_id));
    assert.ok(owners.has(alice.id) && owners.has(bob.id));
  });
  test('the owner reads an order', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    assert.equal((await as(alice).get(`/orders/${placed.id}`)).status, 200);
  });
  test('an admin reads any order', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    assert.equal((await as(admin).get(`/orders/${placed.id}`)).status, 200);
  });
  test('someone else\'s order is 404', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    assert.equal((await as(bob).get(`/orders/${placed.id}`)).status, 404);
  });
  test('an unknown order is 404', async () => {
    assert.equal((await as(admin).get('/orders/999999')).status, 404);
  });
  test('cancelling releases the reservation', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 3 }]);
    const r = await as(alice).post(`/orders/${placed.id}/cancel`);
    assert.equal(r.status, 200);
    assert.equal(r.json.status, 'cancelled');
    assert.deepEqual(await stock(made.id), { product_id: made.id, on_hand: 5, reserved: 0, available: 5 });
  });
  test('cancelling twice is 409', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    await as(alice).post(`/orders/${placed.id}/cancel`);
    assert.equal((await as(alice).post(`/orders/${placed.id}/cancel`)).status, 409);
  });
  test('an admin cancels any order', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    assert.equal((await as(admin).post(`/orders/${placed.id}/cancel`)).status, 200);
  });
  test('someone else cannot cancel an order', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    assert.equal((await as(bob).post(`/orders/${placed.id}/cancel`)).status, 404);
  });
  test('fulfilling takes the stock', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 2 }]);
    const r = await as(admin).post(`/orders/${placed.id}/fulfil`);
    assert.equal(r.status, 200);
    assert.equal(r.json.status, 'fulfilled');
    assert.deepEqual(await stock(made.id), { product_id: made.id, on_hand: 3, reserved: 0, available: 3 });
  });
  test('a user cannot fulfil', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    assert.equal((await as(alice).post(`/orders/${placed.id}/fulfil`)).status, 403);
  });
  test('a cancelled order cannot be fulfilled', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    await as(alice).post(`/orders/${placed.id}/cancel`);
    assert.equal((await as(admin).post(`/orders/${placed.id}/fulfil`)).status, 409);
  });
  test('a fulfilled order cannot be cancelled', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    assert.equal((await as(alice).post(`/orders/${placed.id}/cancel`)).status, 409);
  });
  test('fulfilling twice is 409', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 1 }]);
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    assert.equal((await as(admin).post(`/orders/${placed.id}/fulfil`)).status, 409);
  });
  test('fulfilling an unknown order is 404', async () => {
    assert.equal((await as(admin).post('/orders/999999/fulfil')).status, 404);
  });
});

describe('billing', () => {
  let placed;
  let invoice;
  before(async () => {
    const made = await stocked(10, { price_cents: 700 });
    placed = await order(alice, [{ product_id: made.id, quantity: 3 }]);
  });
  test('no invoice before fulfilment', async () => {
    assert.equal((await as(alice).get(`/orders/${placed.id}/invoice`)).status, 404);
  });
  test('fulfilment issues an invoice', async () => {
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    const r = await as(alice).get(`/orders/${placed.id}/invoice`);
    assert.equal(r.status, 200);
    invoice = r.json;
    assert.deepEqual([r.json.order_id, r.json.user_id, r.json.amount_cents, r.json.status, r.json.paid_at], [placed.id, alice.id, 2100, 'open', null]);
  });
  test('the invoice is due 14 days after issue', () => {
    const issued = new Date(invoice.issued_at);
    assert.ok(!Number.isNaN(issued.getTime()));
    assert.equal(invoice.due_date, isoDate(new Date(Date.UTC(issued.getUTCFullYear(), issued.getUTCMonth(), issued.getUTCDate() + 14))));
  });
  test('an admin reads the invoice', async () => {
    assert.equal((await as(admin).get(`/orders/${placed.id}/invoice`)).status, 200);
  });
  test('someone else cannot read the invoice', async () => {
    assert.equal((await as(bob).get(`/orders/${placed.id}/invoice`)).status, 404);
  });
  test('a user lists their invoices', async () => {
    const r = await as(alice).get('/invoices');
    assert.equal(r.status, 200);
    assert.ok(r.json.some((i) => i.id === invoice.id));
    assert.ok(r.json.every((i) => i.user_id === alice.id));
  });
  test('another user does not see it', async () => {
    const r = await as(bob).get('/invoices');
    assert.ok(!r.json.some((i) => i.id === invoice.id));
  });
  test('an admin lists every invoice', async () => {
    const r = await as(admin).get('/invoices');
    assert.ok(r.json.some((i) => i.id === invoice.id));
  });
  test('someone else cannot pay it', async () => {
    assert.equal((await as(bob).post(`/invoices/${invoice.id}/pay`)).status, 404);
  });
  test('the owner pays it', async () => {
    const r = await as(alice).post(`/invoices/${invoice.id}/pay`);
    assert.equal(r.status, 200);
    assert.equal(r.json.status, 'paid');
    assert.ok(!Number.isNaN(Date.parse(r.json.paid_at)));
  });
  test('paying twice is 409', async () => {
    assert.equal((await as(alice).post(`/invoices/${invoice.id}/pay`)).status, 409);
  });
  test('an admin pays any invoice', async () => {
    const made = await stocked(2);
    const other = await order(bob, [{ product_id: made.id, quantity: 1 }]);
    await as(admin).post(`/orders/${other.id}/fulfil`);
    const issued = (await as(bob).get(`/orders/${other.id}/invoice`)).json;
    assert.equal((await as(admin).post(`/invoices/${issued.id}/pay`)).status, 200);
  });
  test('a cancelled order has no invoice', async () => {
    const made = await stocked(2);
    const cancelled = await order(bob, [{ product_id: made.id, quantity: 1 }]);
    await as(bob).post(`/orders/${cancelled.id}/cancel`);
    assert.equal((await as(bob).get(`/orders/${cancelled.id}/invoice`)).status, 404);
  });
  test('an unknown invoice is 404', async () => {
    assert.equal((await as(admin).post('/invoices/999999/pay')).status, 404);
  });
});

describe('notifications', () => {
  let carol;
  let placed;
  const types = async (who) => (await as(who).get('/notifications')).json.map((n) => [n.type, n.order_id]);
  before(async () => {
    carol = await named('carol');
    const made = await stocked(5);
    placed = await order(carol, [{ product_id: made.id, quantity: 1 }]);
  });
  test('placing an order notifies its owner', async () => {
    const seen = await eventually(async () => (await types(carol)).some(([t, o]) => t === 'order_placed' && o === placed.id));
    assert.ok(seen);
  });
  test('a notification has its fields', async () => {
    const r = await as(carol).get('/notifications');
    assert.equal(r.status, 200);
    const first = r.json[0];
    assert.deepEqual([first.user_id, first.type, first.order_id], [carol.id, 'order_placed', placed.id]);
    assert.ok(Number.isInteger(first.id));
    assert.ok(!Number.isNaN(Date.parse(first.created_at)));
  });
  test('fulfilling notifies the owner', async () => {
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    assert.ok(await eventually(async () => (await types(carol)).some(([t]) => t === 'order_fulfilled')));
  });
  test('paying notifies the owner', async () => {
    const issued = (await as(carol).get(`/orders/${placed.id}/invoice`)).json;
    await as(carol).post(`/invoices/${issued.id}/pay`);
    assert.ok(await eventually(async () => (await types(carol)).some(([t]) => t === 'invoice_paid')));
  });
  test('notifications come in order', async () => {
    assert.deepEqual(
      (await types(carol)).map(([t]) => t),
      ['order_placed', 'order_fulfilled', 'invoice_paid'],
    );
  });
  test('others do not see them', async () => {
    const r = await as(bob).get('/notifications');
    assert.ok(r.json.every((n) => n.user_id === bob.id));
  });
  test('notifications are created in the background', async () => {
    // The request returns before the worker runs: right after placing, the
    // order exists even if its notification is not there yet.
    const made = await stocked(5);
    const r = await as(carol).post('/orders', { lines: [{ product_id: made.id, quantity: 1 }] });
    assert.equal(r.status, 201);
    assert.ok(await eventually(async () => (await types(carol)).some(([t, o]) => t === 'order_placed' && o === r.json.id)));
  });
});

describe('jobs', () => {
  const waitJob = (id) =>
    eventually(async () => {
      const r = await as(admin).get(`/admin/api/jobs/${id}`);
      return ['done', 'failed'].includes(r.json?.status) ? r.json : undefined;
    });
  test('queue a low stock report', async () => {
    const r = await as(admin).post('/admin/api/jobs', { type: 'low_stock_report', params: { threshold: 2 } });
    assert.equal(r.status, 202);
    assert.equal(r.json.type, 'low_stock_report');
    assert.ok(['queued', 'running', 'done'].includes(r.json.status));
    assert.deepEqual(r.json.params, { threshold: 2 });
  });
  test('a low stock report lists products at or under the threshold', async () => {
    const low = await stocked(1);
    const edge = await stocked(3);
    const high = await stocked(9);
    const hidden = await stocked(0);
    await as(admin).put(`/products/${hidden.id}`, { active: false });
    const queued = await as(admin).post('/admin/api/jobs', { type: 'low_stock_report', params: { threshold: 3 } });
    const job = await waitJob(queued.json.id);
    assert.equal(job.status, 'done');
    const listed = job.result.products.map((p) => p.product_id);
    assert.ok(listed.includes(low.id) && listed.includes(edge.id));
    assert.ok(!listed.includes(high.id) && !listed.includes(hidden.id));
    assert.deepEqual(listed, [...listed].sort((a, b) => a - b));
    assert.equal(job.result.products.find((p) => p.product_id === edge.id).available, 3);
  });
  test('a finished job has finished_at', async () => {
    const queued = await as(admin).post('/admin/api/jobs', { type: 'low_stock_report', params: { threshold: 0 } });
    const job = await waitJob(queued.json.id);
    assert.ok(!Number.isNaN(Date.parse(job.finished_at)));
  });
  test('order totals', async () => {
    const queued = await as(admin).post('/admin/api/jobs', { type: 'order_totals', params: {} });
    const job = await waitJob(queued.json.id);
    assert.equal(job.status, 'done');
    const orders = (await as(admin).get('/orders')).json;
    const count = (status) => orders.filter((o) => o.status === status).length;
    const revenue = orders.filter((o) => o.status === 'fulfilled').reduce((sum, o) => sum + o.total_cents, 0);
    assert.deepEqual(job.result, { placed: count('placed'), cancelled: count('cancelled'), fulfilled: count('fulfilled'), revenue_cents: revenue });
  });
  for (const [label, body] of [
    ['an unknown type', { type: 'reindex', params: {} }],
    ['a missing type', { params: {} }],
    ['a negative threshold', { type: 'low_stock_report', params: { threshold: -1 } }],
    ['a fractional threshold', { type: 'low_stock_report', params: { threshold: 1.5 } }],
    ['a missing threshold', { type: 'low_stock_report', params: {} }],
  ]) {
    test(`a job with ${label} is 400`, async () => {
      assert.equal((await as(admin).post('/admin/api/jobs', body)).status, 400);
    });
  }
  test('jobs are listed by id', async () => {
    const r = await as(admin).get('/admin/api/jobs');
    assert.equal(r.status, 200);
    const ids = r.json.map((j) => j.id);
    assert.ok(ids.length >= 3);
    assert.deepEqual(ids, [...ids].sort((a, b) => a - b));
  });
  test('jobs run in the order they were queued', async () => {
    const first = (await as(admin).post('/admin/api/jobs', { type: 'order_totals', params: {} })).json;
    const second = (await as(admin).post('/admin/api/jobs', { type: 'order_totals', params: {} })).json;
    const a = await waitJob(first.id);
    const b = await waitJob(second.id);
    assert.ok(Date.parse(a.finished_at) <= Date.parse(b.finished_at));
  });
  test('an unknown job is 404', async () => {
    assert.equal((await as(admin).get('/admin/api/jobs/999999')).status, 404);
  });
  test('a user cannot queue jobs', async () => {
    assert.equal((await as(alice).post('/admin/api/jobs', { type: 'order_totals', params: {} })).status, 403);
  });
  test('a user cannot read jobs', async () => {
    assert.equal((await as(alice).get('/admin/api/jobs')).status, 403);
  });
});

describe('admin', () => {
  test('the admin page has its sections', async () => {
    const response = await fetch(`${base}/admin`);
    assert.equal(response.status, 200);
    assert.match(response.headers.get('content-type') || '', /text\/html/);
    const html = await response.text();
    for (const id of ['admin-products', 'admin-orders', 'admin-jobs']) assert.match(html, new RegExp(`id=["']${id}["']`), id);
    assert.match(html, /src=["']\/admin\.js["']/);
  });
  test('admin.js is JavaScript', async () => {
    const response = await fetch(`${base}/admin.js`);
    assert.equal(response.status, 200);
    assert.match(response.headers.get('content-type') || '', /javascript/);
  });
  test('admin.js uses the admin API', async () => {
    const script = await (await fetch(`${base}/admin.js`)).text();
    assert.match(script, /fetch\(/);
    assert.match(script, /\/admin\/api\//);
  });
  test('users are listed by id with roles', async () => {
    const r = await as(admin).get('/admin/api/users');
    assert.equal(r.status, 200);
    const ids = r.json.map((u) => u.id);
    assert.deepEqual(ids, [...ids].sort((a, b) => a - b));
    assert.deepEqual(r.json.find((u) => u.id === alice.id), { id: alice.id, email: alice.email, name: 'alice person', role: 'user' });
  });
  test('an admin promotes a user', async () => {
    const dave = await named('dave');
    const r = await as(admin).put(`/admin/api/users/${dave.id}/role`, { role: 'admin' });
    assert.equal(r.status, 200);
    assert.equal(r.json.role, 'admin');
    assert.equal((await as(dave).get('/admin/api/users')).status, 200);
  });
  test('an admin demotes a user', async () => {
    const erin = await named('erin');
    await as(admin).put(`/admin/api/users/${erin.id}/role`, { role: 'admin' });
    const r = await as(admin).put(`/admin/api/users/${erin.id}/role`, { role: 'user' });
    assert.equal(r.json.role, 'user');
    assert.equal((await as(erin).get('/admin/api/users')).status, 403);
  });
  test('an unknown role is 400', async () => {
    assert.equal((await as(admin).put(`/admin/api/users/${bob.id}/role`, { role: 'root' })).status, 400);
  });
  test('an unknown user is 404', async () => {
    assert.equal((await as(admin).put('/admin/api/users/999999/role', { role: 'user' })).status, 404);
  });
  test('an admin cannot change their own role', async () => {
    assert.equal((await as(admin).put(`/admin/api/users/${admin.id}/role`, { role: 'user' })).status, 400);
  });
  test('a user cannot list users', async () => {
    assert.equal((await as(bob).get('/admin/api/users')).status, 403);
  });
  test('a user cannot change roles', async () => {
    assert.equal((await as(bob).put(`/admin/api/users/${bob.id}/role`, { role: 'admin' })).status, 403);
  });
  test('migrations are listed for an admin', async () => {
    const r = await as(admin).get('/admin/api/migrations');
    assert.equal(r.status, 200);
    const versions = r.json.map((m) => m.version);
    assert.ok(versions.length >= 3);
    assert.deepEqual(versions, [...versions].sort());
    assert.ok(r.json.every((m) => !Number.isNaN(Date.parse(m.applied_at))));
  });
  test('a user cannot list migrations', async () => {
    assert.equal((await as(bob).get('/admin/api/migrations')).status, 403);
  });
});

describe('edges', () => {
  test('login returns a token', async () => {
    const r = await call(base, 'POST', '/auth/login', { body: { email: bob.email, password: bob.password } });
    assert.equal(r.status, 200);
    assert.equal(typeof r.json.token, 'string');
  });
  test('an unknown email cannot log in', async () => {
    assert.equal((await call(base, 'POST', '/auth/login', { body: { email: email('ghost'), password: 'whatever1' } })).status, 401);
  });
  test('a three-character sku is allowed', async () => {
    const code = `${String.fromCharCode(65 + (process.pid % 26))}${skuCounter % 10}${(skuCounter + 1) % 10}`;
    skuCounter += 1;
    assert.equal((await as(admin).post('/products', { sku: code, name: 'Short', price_cents: 1 })).status, 201);
  });
  test('a twenty-character sku is allowed', async () => {
    const code = `LONG-${process.pid}-${++skuCounter}`.padEnd(20, 'X').slice(0, 20);
    assert.equal((await as(admin).post('/products', { sku: code, name: 'Long', price_cents: 1 })).status, 201);
  });
  test('a name of 100 characters is allowed', async () => {
    assert.equal((await as(admin).post('/products', { sku: sku(), name: 'n'.repeat(100), price_cents: 1 })).status, 201);
  });
  test('q with no match is an empty list', async () => {
    const r = await as(alice).get('/products?q=nothing-matches-this-text');
    assert.equal(r.status, 200);
    assert.deepEqual(r.json, []);
  });
  test('a product read by a user has every field', async () => {
    const made = await product({ name: 'Fields' });
    const r = await as(alice).get(`/products/${made.id}`);
    for (const field of ['id', 'sku', 'name', 'price_cents', 'active', 'created_at']) assert.ok(field in r.json, field);
  });
  test('a user reads stock', async () => {
    const made = await stocked(2);
    assert.equal((await as(bob).get(`/inventory/${made.id}`)).json.available, 2);
  });
  test('an adjustment has created_at', async () => {
    const made = await product();
    const r = await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: 1, reason: 'r' });
    assert.ok(!Number.isNaN(Date.parse(r.json.created_at)));
  });
  test('stock can be adjusted down to exactly what is reserved', async () => {
    const made = await stocked(5);
    await order(alice, [{ product_id: made.id, quantity: 3 }]);
    assert.equal((await as(admin).post(`/inventory/${made.id}/adjustments`, { delta: -2, reason: 'r' })).status, 201);
    assert.deepEqual(await stock(made.id), { product_id: made.id, on_hand: 3, reserved: 3, available: 0 });
  });
  test('a quantity of 1000 is allowed', async () => {
    const made = await stocked(1000, { price_cents: 1 });
    const r = await as(alice).post('/orders', { lines: [{ product_id: made.id, quantity: 1000 }] });
    assert.equal(r.status, 201);
    assert.equal(r.json.total_cents, 1000);
  });
  test('lines that are not a list are 400', async () => {
    assert.equal((await as(alice).post('/orders', { lines: 'many' })).status, 400);
  });
  test('a product id as a string is 400', async () => {
    const made = await stocked(5);
    assert.equal((await as(alice).post('/orders', { lines: [{ product_id: String(made.id), quantity: 1 }] })).status, 400);
  });
  test('a user without orders lists none', async () => {
    const frank = await named('frank');
    assert.deepEqual((await as(frank).get('/orders')).json, []);
  });
  test('a cancelled order is still listed', async () => {
    const made = await stocked(5);
    const placed = await order(bob, [{ product_id: made.id, quantity: 1 }]);
    await as(bob).post(`/orders/${placed.id}/cancel`);
    const r = await as(bob).get('/orders');
    assert.equal(r.json.find((o) => o.id === placed.id).status, 'cancelled');
  });
  test('an order\'s id is an integer', async () => {
    const made = await stocked(5);
    assert.ok(Number.isInteger((await order(bob, [{ product_id: made.id, quantity: 1 }])).id));
  });
  test('cancelling makes the stock orderable again', async () => {
    const made = await stocked(2);
    const placed = await order(alice, [{ product_id: made.id, quantity: 2 }]);
    await as(alice).post(`/orders/${placed.id}/cancel`);
    assert.equal((await as(bob).post('/orders', { lines: [{ product_id: made.id, quantity: 2 }] })).status, 201);
  });
  test('an invoice amount equals a multi-line order total', async () => {
    const a = await stocked(5, { price_cents: 150 });
    const b = await stocked(5, { price_cents: 275 });
    const placed = await order(bob, [
      { product_id: a.id, quantity: 2 },
      { product_id: b.id, quantity: 3 },
    ]);
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    const issued = (await as(bob).get(`/orders/${placed.id}/invoice`)).json;
    assert.equal(issued.amount_cents, 2 * 150 + 3 * 275);
    assert.equal(issued.amount_cents, placed.total_cents);
  });
  test('an invoice due date is a YYYY-MM-DD date', async () => {
    const made = await stocked(2);
    const placed = await order(bob, [{ product_id: made.id, quantity: 1 }]);
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    const issued = (await as(bob).get(`/orders/${placed.id}/invoice`)).json;
    assert.match(issued.due_date, /^\d{4}-\d{2}-\d{2}$/);
    assert.ok(Number.isInteger(issued.id));
  });
  test('a paid invoice is listed as paid', async () => {
    const made = await stocked(2);
    const placed = await order(bob, [{ product_id: made.id, quantity: 1 }]);
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    const issued = (await as(bob).get(`/orders/${placed.id}/invoice`)).json;
    await as(bob).post(`/invoices/${issued.id}/pay`);
    const listed = (await as(bob).get('/invoices')).json.find((i) => i.id === issued.id);
    assert.equal(listed.status, 'paid');
  });
  test('invoices are listed by id', async () => {
    const ids = (await as(admin).get('/invoices')).json.map((i) => i.id);
    assert.deepEqual(ids, [...ids].sort((a, b) => a - b));
  });
  test('fulfilling another user\'s order notifies that user, not the admin', async () => {
    const made = await stocked(2);
    const gina = await named('gina');
    const placed = await order(gina, [{ product_id: made.id, quantity: 1 }]);
    await as(admin).post(`/orders/${placed.id}/fulfil`);
    assert.ok(
      await eventually(async () => (await as(gina).get('/notifications')).json.some((n) => n.type === 'order_fulfilled' && n.order_id === placed.id)),
    );
    const adminSeen = (await as(admin).get('/notifications')).json;
    assert.ok(!adminSeen.some((n) => n.order_id === placed.id));
  });
  test('notifications are listed by id', async () => {
    const ids = (await as(alice).get('/notifications')).json.map((n) => n.id);
    assert.deepEqual(ids, [...ids].sort((a, b) => a - b));
  });
  test('a threshold of 0 lists products with nothing available', async () => {
    const empty = await stocked(0);
    const queued = await as(admin).post('/admin/api/jobs', { type: 'low_stock_report', params: { threshold: 0 } });
    const job = await eventually(async () => {
      const r = await as(admin).get(`/admin/api/jobs/${queued.json.id}`);
      return r.json?.status === 'done' ? r.json : undefined;
    });
    assert.ok(job.result.products.some((p) => p.product_id === empty.id && p.available === 0));
  });
  test('a job type is matched exactly', async () => {
    assert.equal((await as(admin).post('/admin/api/jobs', { type: 'LOW_STOCK_REPORT', params: { threshold: 1 } })).status, 400);
  });
  test('a job has its fields', async () => {
    const r = await as(admin).post('/admin/api/jobs', { type: 'order_totals', params: {} });
    for (const field of ['id', 'type', 'status', 'params', 'result', 'created_at', 'finished_at']) assert.ok(field in r.json, field);
    assert.ok(Number.isInteger(r.json.id));
  });
  test('order totals keep their params', async () => {
    const r = await as(admin).post('/admin/api/jobs', { type: 'order_totals', params: {} });
    assert.deepEqual(r.json.params, {});
  });
  test('a promoted admin manages the catalog', async () => {
    const hank = await named('hank');
    await as(admin).put(`/admin/api/users/${hank.id}/role`, { role: 'admin' });
    assert.equal((await as(hank).post('/products', { sku: sku(), name: 'By Hank', price_cents: 5 })).status, 201);
  });
  test('a promoted admin fulfils orders', async () => {
    const ivy = await named('ivy');
    await as(admin).put(`/admin/api/users/${ivy.id}/role`, { role: 'admin' });
    const made = await stocked(2);
    const placed = await order(bob, [{ product_id: made.id, quantity: 1 }]);
    assert.equal((await as(ivy).post(`/orders/${placed.id}/fulfil`)).status, 200);
  });
  test('the admin is listed with the admin role', async () => {
    const r = await as(admin).get('/admin/api/users');
    assert.equal(r.json.find((u) => u.id === admin.id).role, 'admin');
  });
  test('the admin page needs no token', async () => {
    assert.equal((await fetch(`${base}/admin`)).status, 200);
  });
  test('a role sent as a number is 400', async () => {
    assert.equal((await as(admin).put(`/admin/api/users/${bob.id}/role`, { role: 1 })).status, 400);
  });
  test('the user list never includes passwords', async () => {
    const r = await as(admin).get('/admin/api/users');
    assert.ok(!r.text.includes(alice.password));
    assert.ok(r.json.every((u) => !('password' in u) && !('hash' in u)));
  });
  test('a body that is a JSON array is 400', async () => {
    assert.equal((await call(base, 'POST', '/orders', { token: alice.token, raw: '[1]' })).status, 400);
  });
});

describe('durability', () => {
  test('orders and stock survive a restart', async () => {
    const made = await stocked(5);
    const placed = await order(alice, [{ product_id: made.id, quantity: 2 }]);
    await server.stop();
    server = await startServer({ databasePath: db.path });
    base = server.base;
    const login = await call(base, 'POST', '/auth/login', { body: { email: alice.email, password: alice.password } });
    assert.equal(login.status, 200);
    alice.token = login.json.token;
    const adminLogin = await call(base, 'POST', '/auth/login', { body: { email: admin.email, password: admin.password } });
    admin.token = adminLogin.json.token;
    assert.equal((await as(alice).get(`/orders/${placed.id}`)).json.status, 'placed');
    assert.equal((await stock(made.id)).reserved, 2);
  });
  test('a restart applies no migration twice', async () => {
    const r = await as(admin).get('/admin/api/migrations');
    const versions = r.json.map((m) => m.version);
    assert.equal(new Set(versions).size, versions.length);
  });
});
