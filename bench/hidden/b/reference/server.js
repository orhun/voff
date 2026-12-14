// Reference implementation of tier B, kept with the hidden tests to show
// they can be passed. Never given to an agent.
const http = require('node:http');
const crypto = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { DatabaseSync } = require('node:sqlite');

const db = new DatabaseSync(process.env.DATABASE_PATH || 'data.db');
db.exec(`
  PRAGMA foreign_keys = ON;
  CREATE TABLE IF NOT EXISTS users (id INTEGER PRIMARY KEY, email TEXT NOT NULL, name TEXT NOT NULL, salt TEXT, hash TEXT);
  CREATE TABLE IF NOT EXISTS tokens (token TEXT PRIMARY KEY, user_id INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL, description TEXT NOT NULL,
    owner_id INTEGER NOT NULL, created_at TEXT NOT NULL);
  CREATE TABLE IF NOT EXISTS members (project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL, PRIMARY KEY (project_id, user_id));
  CREATE TABLE IF NOT EXISTS tasks (id INTEGER PRIMARY KEY, project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    title TEXT NOT NULL, status TEXT NOT NULL, assignee_id INTEGER, due_date TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
  CREATE TABLE IF NOT EXISTS comments (id INTEGER PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
    author_id INTEGER NOT NULL, body TEXT NOT NULL, created_at TEXT NOT NULL);
`);

const hash = (password, salt) => crypto.scryptSync(password, salt, 32).toString('hex');
const now = () => new Date().toISOString();
class HttpError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}
const check = (ok, status, message) => {
  if (!ok) throw new HttpError(status, message);
};
const str = (value, min, max) => typeof value === 'string' && value.length >= min && value.length <= max;
const validDate = (value) => {
  if (value === null) return true;
  if (typeof value !== 'string' || !/^\d{4}-\d{2}-\d{2}$/.test(value)) return false;
  const date = new Date(`${value}T00:00:00Z`);
  return !Number.isNaN(date.getTime()) && date.toISOString().slice(0, 10) === value;
};
const STATUSES = ['todo', 'doing', 'done'];

const isMember = (projectId, userId) => !!db.prepare('SELECT 1 FROM members WHERE project_id = ? AND user_id = ?').get(projectId, userId);
const projectFor = (id, userId) => {
  const project = db.prepare('SELECT * FROM projects WHERE id = ?').get(Number(id));
  check(project && isMember(project.id, userId), 404, 'project not found');
  return project;
};
const taskFor = (id, userId) => {
  const task = db.prepare('SELECT * FROM tasks WHERE id = ?').get(Number(id));
  check(task && isMember(task.project_id, userId), 404, 'task not found');
  return task;
};
const projectJson = (p) => ({ id: p.id, name: p.name, description: p.description, owner_id: p.owner_id, created_at: p.created_at });
const taskJson = (t) => ({
  id: t.id,
  project_id: t.project_id,
  title: t.title,
  status: t.status,
  assignee_id: t.assignee_id,
  due_date: t.due_date,
  created_at: t.created_at,
  updated_at: t.updated_at,
});

function taskFields(body, projectId, partial) {
  const fields = {};
  if (body.title !== undefined || !partial) {
    check(str(body.title, 1, 200), 400, 'invalid title');
    fields.title = body.title;
  }
  if (body.status !== undefined) {
    check(STATUSES.includes(body.status), 400, 'invalid status');
    fields.status = body.status;
  }
  if (body.assignee_id !== undefined) {
    check(body.assignee_id === null || (Number.isInteger(body.assignee_id) && isMember(projectId, body.assignee_id)), 400, 'invalid assignee');
    fields.assignee_id = body.assignee_id;
  }
  if (body.due_date !== undefined) {
    check(validDate(body.due_date), 400, 'invalid due_date');
    fields.due_date = body.due_date;
  }
  return fields;
}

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
    check(typeof body.password === 'string' && body.password.length >= 8, 400, 'password too short');
    check(str(body.name, 1, 100), 400, 'invalid name');
    check(!db.prepare('SELECT 1 FROM users WHERE lower(email) = ?').get(body.email.toLowerCase()), 409, 'email taken');
    const salt = crypto.randomBytes(16).toString('hex');
    const id = Number(db.prepare('INSERT INTO users (email, name, salt, hash) VALUES (?, ?, ?, ?)').run(body.email, body.name, salt, hash(body.password, salt)).lastInsertRowid);
    return [201, { id, email: body.email, name: body.name }];
  },
  true,
);
route(
  'POST',
  '/auth/login',
  ({ body }) => {
    const row = typeof body.email === 'string' && db.prepare('SELECT * FROM users WHERE lower(email) = ?').get(body.email.toLowerCase());
    check(row && typeof body.password === 'string' && hash(body.password, row.salt) === row.hash, 401, 'invalid credentials');
    const token = crypto.randomBytes(24).toString('hex');
    db.prepare('INSERT INTO tokens (token, user_id) VALUES (?, ?)').run(token, row.id);
    return [200, { token }];
  },
  true,
);
route('POST', '/auth/logout', ({ token }) => {
  db.prepare('DELETE FROM tokens WHERE token = ?').run(token);
  return [204];
});
route('GET', '/me', ({ user }) => [200, { id: user.id, email: user.email, name: user.name }]);

route('POST', '/projects', ({ body, user }) => {
  check(str(body.name, 1, 100), 400, 'invalid name');
  check(body.description === undefined || typeof body.description === 'string', 400, 'invalid description');
  const id = Number(
    db.prepare('INSERT INTO projects (name, description, owner_id, created_at) VALUES (?, ?, ?, ?)').run(body.name, body.description ?? '', user.id, now()).lastInsertRowid,
  );
  db.prepare('INSERT INTO members (project_id, user_id) VALUES (?, ?)').run(id, user.id);
  return [201, projectJson(db.prepare('SELECT * FROM projects WHERE id = ?').get(id))];
});
route('GET', '/projects', ({ user }) => [
  200,
  db.prepare('SELECT p.* FROM projects p JOIN members m ON m.project_id = p.id WHERE m.user_id = ? ORDER BY p.id').all(user.id).map(projectJson),
]);
route('GET', '/projects/:id', ({ params, user }) => [200, projectJson(projectFor(params.id, user.id))]);
route('PUT', '/projects/:id', ({ params, user, body }) => {
  const project = projectFor(params.id, user.id);
  check(project.owner_id === user.id, 403, 'owner only');
  check(body.name === undefined || str(body.name, 1, 100), 400, 'invalid name');
  check(body.description === undefined || typeof body.description === 'string', 400, 'invalid description');
  db.prepare('UPDATE projects SET name = ?, description = ? WHERE id = ?').run(body.name ?? project.name, body.description ?? project.description, project.id);
  return [200, projectJson(db.prepare('SELECT * FROM projects WHERE id = ?').get(project.id))];
});
route('DELETE', '/projects/:id', ({ params, user }) => {
  const project = projectFor(params.id, user.id);
  check(project.owner_id === user.id, 403, 'owner only');
  db.prepare('DELETE FROM projects WHERE id = ?').run(project.id);
  return [204];
});
route('POST', '/projects/:id/members', ({ params, user, body }) => {
  const project = projectFor(params.id, user.id);
  check(project.owner_id === user.id, 403, 'owner only');
  const added = typeof body.email === 'string' && db.prepare('SELECT * FROM users WHERE lower(email) = ?').get(body.email.toLowerCase());
  check(added, 404, 'no such user');
  check(!isMember(project.id, added.id), 409, 'already a member');
  db.prepare('INSERT INTO members (project_id, user_id) VALUES (?, ?)').run(project.id, added.id);
  return [201, { user_id: added.id, email: added.email, name: added.name }];
});
route('GET', '/projects/:id/members', ({ params, user }) => {
  const project = projectFor(params.id, user.id);
  const rows = db.prepare('SELECT u.id, u.email, u.name FROM members m JOIN users u ON u.id = m.user_id WHERE m.project_id = ? ORDER BY u.id').all(project.id);
  return [200, rows.map((u) => ({ user_id: u.id, email: u.email, name: u.name, role: u.id === project.owner_id ? 'owner' : 'member' }))];
});
route('DELETE', '/projects/:id/members/:userId', ({ params, user }) => {
  const project = projectFor(params.id, user.id);
  check(project.owner_id === user.id, 403, 'owner only');
  const removed = Number(params.userId);
  check(removed !== project.owner_id, 400, 'cannot remove the owner');
  check(isMember(project.id, removed), 404, 'not a member');
  db.prepare('DELETE FROM members WHERE project_id = ? AND user_id = ?').run(project.id, removed);
  return [204];
});

route('POST', '/projects/:id/tasks', ({ params, user, body }) => {
  const project = projectFor(params.id, user.id);
  const fields = { status: 'todo', assignee_id: null, due_date: null, ...taskFields(body, project.id, false) };
  const stamp = now();
  const id = Number(
    db
      .prepare('INSERT INTO tasks (project_id, title, status, assignee_id, due_date, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)')
      .run(project.id, fields.title, fields.status, fields.assignee_id, fields.due_date, stamp, stamp).lastInsertRowid,
  );
  return [201, taskJson(db.prepare('SELECT * FROM tasks WHERE id = ?').get(id))];
});
route('GET', '/projects/:id/tasks', ({ params, user, query }) => {
  const project = projectFor(params.id, user.id);
  let rows = db.prepare('SELECT * FROM tasks WHERE project_id = ? ORDER BY id').all(project.id);
  if (query.get('status')) rows = rows.filter((t) => t.status === query.get('status'));
  if (query.get('assignee_id')) rows = rows.filter((t) => t.assignee_id === Number(query.get('assignee_id')));
  return [200, rows.map(taskJson)];
});
route('GET', '/projects/:id/summary', ({ params, user }) => {
  const project = projectFor(params.id, user.id);
  const today = new Date().toISOString().slice(0, 10);
  const rows = db.prepare('SELECT status, due_date FROM tasks WHERE project_id = ?').all(project.id);
  const summary = { todo: 0, doing: 0, done: 0, overdue: 0 };
  for (const row of rows) {
    summary[row.status] += 1;
    if (row.status !== 'done' && row.due_date && row.due_date < today) summary.overdue += 1;
  }
  return [200, summary];
});
route('GET', '/tasks/:id', ({ params, user }) => [200, taskJson(taskFor(params.id, user.id))]);
route('PUT', '/tasks/:id', ({ params, user, body }) => {
  const task = taskFor(params.id, user.id);
  const merged = { ...task, ...taskFields(body, task.project_id, true), updated_at: now() };
  db.prepare('UPDATE tasks SET title = ?, status = ?, assignee_id = ?, due_date = ?, updated_at = ? WHERE id = ?').run(
    merged.title,
    merged.status,
    merged.assignee_id,
    merged.due_date,
    merged.updated_at,
    task.id,
  );
  return [200, taskJson(db.prepare('SELECT * FROM tasks WHERE id = ?').get(task.id))];
});
route('DELETE', '/tasks/:id', ({ params, user }) => {
  db.prepare('DELETE FROM tasks WHERE id = ?').run(taskFor(params.id, user.id).id);
  return [204];
});

route('POST', '/tasks/:id/comments', ({ params, user, body }) => {
  const task = taskFor(params.id, user.id);
  check(str(body.body, 1, 1000), 400, 'invalid body');
  const id = Number(db.prepare('INSERT INTO comments (task_id, author_id, body, created_at) VALUES (?, ?, ?, ?)').run(task.id, user.id, body.body, now()).lastInsertRowid);
  return [201, db.prepare('SELECT * FROM comments WHERE id = ?').get(id)];
});
route('GET', '/tasks/:id/comments', ({ params, user }) => [
  200,
  db.prepare('SELECT * FROM comments WHERE task_id = ? ORDER BY id').all(taskFor(params.id, user.id).id).map((c) => ({ ...c })),
]);
route('DELETE', '/comments/:id', ({ params, user }) => {
  const comment = db.prepare('SELECT c.*, t.project_id FROM comments c JOIN tasks t ON t.id = c.task_id WHERE c.id = ?').get(Number(params.id));
  check(comment && isMember(comment.project_id, user.id), 404, 'comment not found');
  check(comment.author_id === user.id, 403, 'author only');
  db.prepare('DELETE FROM comments WHERE id = ?').run(comment.id);
  return [204];
});

const page = fs.readFileSync(path.join(__dirname, 'public', 'index.html'));
const script = fs.readFileSync(path.join(__dirname, 'public', 'app.js'));

const server = http.createServer((req, res) => {
  const url = new URL(req.url, 'http://x');
  if (req.method === 'GET' && url.pathname === '/') {
    res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
    return res.end(page);
  }
  if (req.method === 'GET' && url.pathname === '/app.js') {
    res.writeHead(200, { 'content-type': 'text/javascript' });
    return res.end(script);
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
    if (body === null || typeof body !== 'object') return reply(400, { error: 'invalid JSON' });
    const match = routes.map((r) => ({ r, m: r.method === req.method && url.pathname.match(r.regex) })).find((x) => x.m);
    if (!match) return reply(404, { error: 'not found' });
    const header = req.headers.authorization || '';
    const token = header.startsWith('Bearer ') ? header.slice(7) : '';
    const session = token && db.prepare('SELECT u.* FROM tokens t JOIN users u ON u.id = t.user_id WHERE t.token = ?').get(token);
    if (!match.r.open && !session) return reply(401, { error: 'unauthorized' });
    const params = Object.fromEntries(match.r.keys.map((key, i) => [key, match.m[i + 1]]));
    try {
      const [status, result] = match.r.handler({ body, user: session, token, params, query: url.searchParams });
      reply(status, result);
    } catch (error) {
      if (error instanceof HttpError) return reply(error.status, { error: error.message });
      reply(500, { error: 'internal error' });
    }
  });
});

server.listen(Number(process.env.PORT || 3000), '127.0.0.1');
