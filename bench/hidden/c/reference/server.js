// Reference implementation of tier C, kept with the hidden tests to show
// they can be passed. Never given to an agent.
const http = require('node:http');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { HttpError, check, now, open, migrate } = require('./src/shared/db');
const catalog = require('./src/modules/catalog');
const inventory = require('./src/modules/inventory');
const orders = require('./src/modules/orders');
const billingModule = require('./src/modules/billing');
const notifications = require('./src/modules/notifications');

const db = open();
migrate(db);
const hash = (password, salt) => crypto.scryptSync(password, salt, 32).toString('hex');

const routes = [];
const route = (method, pattern, handler, open = false) => {
  const keys = [];
  const regex = new RegExp(`^${pattern.replace(/:(\w+)/g, (_, key) => (keys.push(key), '([^/]+)'))}$`);
  routes.push({ method, regex, keys, handler, open });
};

route('GET', '/health', () => [200, { status: 'ok' }], true);
route(
  'POST',
  '/auth/register',
  ({ body }) => {
    check(typeof body.email === 'string' && body.email.includes('@'), 400, 'invalid email');
    check(typeof body.password === 'string' && body.password.length >= 8, 400, 'short password');
    check(typeof body.name === 'string' && body.name.length >= 1 && body.name.length <= 100, 400, 'invalid name');
    check(!db.prepare('SELECT 1 FROM users WHERE lower(email) = ?').get(body.email.toLowerCase()), 409, 'email taken');
    const role = db.prepare('SELECT COUNT(*) AS n FROM users').get().n === 0 ? 'admin' : 'user';
    const salt = crypto.randomBytes(16).toString('hex');
    const id = Number(db.prepare('INSERT INTO users (email, name, role, salt, hash) VALUES (?, ?, ?, ?, ?)').run(body.email, body.name, role, salt, hash(body.password, salt)).lastInsertRowid);
    return [201, { id, email: body.email, name: body.name, role }];
  },
  true,
);
route(
  'POST',
  '/auth/login',
  ({ body }) => {
    const u = typeof body.email === 'string' && db.prepare('SELECT * FROM users WHERE lower(email) = ?').get(body.email.toLowerCase());
    check(u && typeof body.password === 'string' && hash(body.password, u.salt) === u.hash, 401, 'invalid credentials');
    const token = crypto.randomBytes(24).toString('hex');
    db.prepare('INSERT INTO tokens (token, user_id) VALUES (?, ?)').run(token, u.id);
    return [200, { token }];
  },
  true,
);
const userJson = (u) => ({ id: u.id, email: u.email, name: u.name, role: u.role });
route('GET', '/me', ({ user }) => [200, userJson(user)]);

catalog.register(route, db);
inventory.register(route, db);
const billing = billingModule.create(db);
orders.register(route, db, billing);
billing.register(route);
notifications.register(route, db);

// Background jobs.
const JOB_TYPES = {
  low_stock_report: {
    valid: (p) => p && Number.isInteger(p.threshold) && p.threshold >= 0,
    run: (p) => ({
      products: db
        .prepare('SELECT s.product_id, s.on_hand - s.reserved AS available FROM stock s JOIN products p ON p.id = s.product_id WHERE p.active = 1 AND s.on_hand - s.reserved <= ? ORDER BY s.product_id')
        .all(p.threshold)
        .map((r) => ({ ...r })),
    }),
  },
  order_totals: {
    valid: (p) => p && typeof p === 'object' && !Array.isArray(p),
    run: () => {
      const count = (s) => db.prepare('SELECT COUNT(*) AS n FROM orders WHERE status = ?').get(s).n;
      const revenue = db.prepare("SELECT COALESCE(SUM(total_cents), 0) AS n FROM orders WHERE status = 'fulfilled'").get().n;
      return { placed: count('placed'), cancelled: count('cancelled'), fulfilled: count('fulfilled'), revenue_cents: revenue };
    },
  },
};
const jobJson = (j) => ({ id: j.id, type: j.type, status: j.status, params: JSON.parse(j.params), result: j.result ? JSON.parse(j.result) : null, created_at: j.created_at, finished_at: j.finished_at });
route('POST', '/admin/api/jobs', ({ body, admin }) => {
  admin();
  const type = JOB_TYPES[body.type];
  check(typeof body.type === 'string' && Object.hasOwn(JOB_TYPES, body.type) && type.valid(body.params), 400, 'invalid job');
  const id = Number(db.prepare("INSERT INTO jobs (type, status, params, created_at) VALUES (?, 'queued', ?, ?)").run(body.type, JSON.stringify(body.params), now()).lastInsertRowid);
  return [202, jobJson(db.prepare('SELECT * FROM jobs WHERE id = ?').get(id))];
});
route('GET', '/admin/api/jobs', ({ admin }) => {
  admin();
  return [200, db.prepare('SELECT * FROM jobs ORDER BY id').all().map(jobJson)];
});
route('GET', '/admin/api/jobs/:id', ({ params, admin }) => {
  admin();
  const j = db.prepare('SELECT * FROM jobs WHERE id = ?').get(Number(params.id));
  check(j, 404, 'job not found');
  return [200, jobJson(j)];
});
setInterval(() => {
  notifications.deliver(db);
  const j = db.prepare("SELECT * FROM jobs WHERE status = 'queued' ORDER BY id LIMIT 1").get();
  if (!j) return;
  db.prepare("UPDATE jobs SET status = 'running' WHERE id = ?").run(j.id);
  try {
    const result = JOB_TYPES[j.type].run(JSON.parse(j.params));
    db.prepare("UPDATE jobs SET status = 'done', result = ?, finished_at = ? WHERE id = ?").run(JSON.stringify(result), now(), j.id);
  } catch (error) {
    db.prepare("UPDATE jobs SET status = 'failed', result = ?, finished_at = ? WHERE id = ?").run(JSON.stringify({ error: String(error) }), now(), j.id);
  }
}, 50);

// Admin.
route('GET', '/admin/api/users', ({ admin }) => {
  admin();
  return [200, db.prepare('SELECT * FROM users ORDER BY id').all().map(userJson)];
});
route('PUT', '/admin/api/users/:id/role', ({ params, body, user, admin }) => {
  admin();
  const target = db.prepare('SELECT * FROM users WHERE id = ?').get(Number(params.id));
  check(target, 404, 'user not found');
  check(body.role === 'admin' || body.role === 'user', 400, 'invalid role');
  check(target.id !== user.id, 400, 'cannot change your own role');
  db.prepare('UPDATE users SET role = ? WHERE id = ?').run(body.role, target.id);
  return [200, userJson(db.prepare('SELECT * FROM users WHERE id = ?').get(target.id))];
});
route('GET', '/admin/api/migrations', ({ admin }) => {
  admin();
  return [200, db.prepare('SELECT version, applied_at FROM schema_migrations ORDER BY version').all().map((m) => ({ ...m }))];
});

const files = {
  '/admin': ['text/html; charset=utf-8', fs.readFileSync(path.join(__dirname, 'public', 'admin.html'))],
  '/admin.js': ['text/javascript', fs.readFileSync(path.join(__dirname, 'public', 'admin.js'))],
};

http
  .createServer((req, res) => {
    const url = new URL(req.url, 'http://x');
    if (req.method === 'GET' && files[url.pathname]) {
      const [type, content] = files[url.pathname];
      res.writeHead(200, { 'content-type': type });
      return res.end(content);
    }
    let text = '';
    req.on('data', (chunk) => (text += chunk));
    req.on('end', () => {
      const reply = (status, body) => {
        res.writeHead(status, { 'content-type': 'application/json' });
        res.end(body === undefined ? '' : JSON.stringify(body));
      };
      let body = {};
      if (text) {
        try {
          body = JSON.parse(text);
        } catch {
          return reply(400, { error: 'invalid JSON' });
        }
      }
      if (body === null || typeof body !== 'object' || Array.isArray(body)) return reply(400, { error: 'invalid JSON' });
      const match = routes.map((r) => ({ r, m: r.method === req.method && url.pathname.match(r.regex) })).find((x) => x.m);
      if (!match) return reply(404, { error: 'not found' });
      const header = req.headers.authorization || '';
      const token = header.startsWith('Bearer ') ? header.slice(7) : '';
      const user = token && db.prepare('SELECT u.* FROM tokens t JOIN users u ON u.id = t.user_id WHERE t.token = ?').get(token);
      if (!match.r.open && !user) return reply(401, { error: 'unauthorized' });
      const params = Object.fromEntries(match.r.keys.map((key, i) => [key, match.m[i + 1]]));
      const admin = () => {
        if (user.role !== 'admin') throw new HttpError(403, 'admin only');
      };
      try {
        const [status, result] = match.r.handler({ body, user, params, query: url.searchParams, admin });
        reply(status, result);
      } catch (error) {
        if (error instanceof HttpError) return reply(error.status, { error: error.message });
        console.error(error);
        reply(500, { error: 'internal error' });
      }
    });
  })
  .listen(Number(process.env.PORT || 3000), '127.0.0.1');
