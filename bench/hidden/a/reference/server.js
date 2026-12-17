// Reference implementation of tier A, kept with the hidden tests to show
// they can be passed. Never given to an agent.
const http = require('node:http');
const crypto = require('node:crypto');
const { DatabaseSync } = require('node:sqlite');

const db = new DatabaseSync(process.env.DATABASE_PATH || 'data.db');
db.exec(`
  CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, email TEXT UNIQUE NOT NULL, salt TEXT, hash TEXT);
  CREATE TABLE IF NOT EXISTS tokens (token TEXT PRIMARY KEY, user_id INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, title TEXT NOT NULL,
    body TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
`);

const hash = (password, salt) => crypto.scryptSync(password, salt, 32).toString('hex');
const send = (res, status, body) => {
  res.writeHead(status, { 'content-type': 'application/json' });
  res.end(body === undefined ? '' : JSON.stringify(body));
};
const fail = (res, status, error) => send(res, status, { error });
const note = (row) => ({ id: row.id, title: row.title, body: row.body, created_at: row.created_at, updated_at: row.updated_at });

function readBody(req) {
  return new Promise((resolve) => {
    let text = '';
    req.on('data', (chunk) => (text += chunk));
    req.on('end', () => {
      if (!text) return resolve({});
      try {
        resolve(JSON.parse(text));
      } catch {
        resolve(null);
      }
    });
  });
}

const server = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://x');
  const path = url.pathname;
  const body = ['POST', 'PUT'].includes(req.method) ? await readBody(req) : {};
  if (body === null || typeof body !== 'object') return fail(res, 400, 'invalid JSON');
  if (req.method === 'GET' && path === '/health') return send(res, 200, { status: 'ok' });
  if (req.method === 'POST' && path === '/auth/register') {
    const { email, password } = body;
    if (typeof email !== 'string' || !email.includes('@')) return fail(res, 400, 'invalid email');
    if (typeof password !== 'string' || password.length < 8) return fail(res, 400, 'password too short');
    const lower = email.toLowerCase();
    if (db.prepare('SELECT id FROM users WHERE lower(email) = ?').get(lower)) return fail(res, 409, 'email taken');
    const salt = crypto.randomBytes(16).toString('hex');
    const { lastInsertRowid } = db.prepare('INSERT INTO users (email, salt, hash) VALUES (?, ?, ?)').run(email, salt, hash(password, salt));
    return send(res, 201, { id: Number(lastInsertRowid), email });
  }
  if (req.method === 'POST' && path === '/auth/login') {
    const { email, password } = body;
    const row = typeof email === 'string' && db.prepare('SELECT * FROM users WHERE lower(email) = ?').get(email.toLowerCase());
    if (!row || typeof password !== 'string' || hash(password, row.salt) !== row.hash) return fail(res, 401, 'invalid credentials');
    const token = crypto.randomBytes(24).toString('hex');
    db.prepare('INSERT INTO tokens (token, user_id) VALUES (?, ?)').run(token, row.id);
    return send(res, 200, { token });
  }
  const header = req.headers.authorization || '';
  const session = header.startsWith('Bearer ') && db.prepare('SELECT user_id FROM tokens WHERE token = ?').get(header.slice(7));
  const known = path === '/me' || path === '/notes' || /^\/notes\/[^/]+$/.test(path);
  if (!known) return fail(res, 404, 'not found');
  if (!session) return fail(res, 401, 'unauthorized');
  const userId = session.user_id;
  if (req.method === 'GET' && path === '/me') {
    const row = db.prepare('SELECT id, email FROM users WHERE id = ?').get(userId);
    return send(res, 200, { id: row.id, email: row.email });
  }
  const valid = (title, text, partial) =>
    (title === undefined ? partial : typeof title === 'string' && title.length >= 1 && title.length <= 200) &&
    (text === undefined || typeof text === 'string');
  if (path === '/notes') {
    if (req.method === 'GET') {
      return send(res, 200, db.prepare('SELECT * FROM notes WHERE user_id = ? ORDER BY id').all(userId).map(note));
    }
    if (req.method === 'POST') {
      if (!valid(body.title, body.body, false)) return fail(res, 400, 'invalid note');
      const now = new Date().toISOString();
      const { lastInsertRowid } = db
        .prepare('INSERT INTO notes (user_id, title, body, created_at, updated_at) VALUES (?, ?, ?, ?, ?)')
        .run(userId, body.title, body.body ?? '', now, now);
      return send(res, 201, note(db.prepare('SELECT * FROM notes WHERE id = ?').get(lastInsertRowid)));
    }
    return fail(res, 404, 'not found');
  }
  const id = Number(path.split('/')[2]);
  const row = db.prepare('SELECT * FROM notes WHERE id = ? AND user_id = ?').get(id, userId);
  if (!row) return fail(res, 404, 'not found');
  if (req.method === 'GET') return send(res, 200, note(row));
  if (req.method === 'PUT') {
    if (!valid(body.title, body.body, true)) return fail(res, 400, 'invalid note');
    const now = new Date().toISOString();
    db.prepare('UPDATE notes SET title = ?, body = ?, updated_at = ? WHERE id = ?').run(
      body.title ?? row.title,
      body.body ?? row.body,
      now,
      id,
    );
    return send(res, 200, note(db.prepare('SELECT * FROM notes WHERE id = ?').get(id)));
  }
  if (req.method === 'DELETE') {
    db.prepare('DELETE FROM notes WHERE id = ?').run(id);
    return send(res, 204);
  }
  return fail(res, 404, 'not found');
});

server.listen(Number(process.env.PORT || 3000), '127.0.0.1');
