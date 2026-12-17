// Hidden acceptance tests for tier B (bench/specs/b/spec.md).
import { test, before, after, describe } from 'node:test';
import assert from 'node:assert/strict';
import { startServer, tempDatabase, call, email, user, ownTests, workspaceFile } from '../lib.mjs';

const db = tempDatabase();
let server;
let base;
let owner;
let member;
let outsider;
let project;

const named = (prefix) => user(base, prefix, { name: `${prefix} person` });
const today = () => new Date().toISOString().slice(0, 10);
const daysFromToday = (days) => new Date(Date.now() + days * 86400000).toISOString().slice(0, 10);

before(async () => {
  server = await startServer({ databasePath: db.path });
  base = server.base;
  owner = await named('owner');
  member = await named('member');
  outsider = await named('outsider');
  const made = await call(base, 'POST', '/projects', { token: owner.token, body: { name: 'Main', description: 'd' } });
  project = made.json;
  await call(base, 'POST', `/projects/${project.id}/members`, { token: owner.token, body: { email: member.email } });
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
  test('register returns id, email and name only', async () => {
    const address = email('reg');
    const r = await call(base, 'POST', '/auth/register', { body: { email: address, password: 'longenough', name: 'Reg' } });
    assert.equal(r.status, 201);
    assert.equal(r.json.email, address);
    assert.equal(r.json.name, 'Reg');
    assert.ok(Number.isInteger(r.json.id));
    assert.ok(!r.text.includes('longenough'));
  });
  for (const [label, body] of [
    ['an email without @', { email: 'nobody', password: 'longenough', name: 'N' }],
    ['a short password', { email: 'x@example.com', password: 'short', name: 'N' }],
    ['a missing name', { email: 'y@example.com', password: 'longenough' }],
    ['an empty name', { email: 'z@example.com', password: 'longenough', name: '' }],
    ['a name over 100 characters', { email: 'w@example.com', password: 'longenough', name: 'n'.repeat(101) }],
  ]) {
    test(`register rejects ${label}`, async () => {
      const r = await call(base, 'POST', '/auth/register', { body });
      assert.equal(r.status, 400);
      assert.equal(typeof r.json?.error, 'string');
    });
  }
  test('register rejects a duplicate email case-insensitively', async () => {
    const r = await call(base, 'POST', '/auth/register', {
      body: { email: owner.email.toUpperCase(), password: 'longenough', name: 'Dup' },
    });
    assert.equal(r.status, 409);
  });
  test('login with a wrong password is 401', async () => {
    const r = await call(base, 'POST', '/auth/login', { body: { email: owner.email, password: 'wrong wrong' } });
    assert.equal(r.status, 401);
  });
  test('login returns a token', async () => {
    const r = await call(base, 'POST', '/auth/login', { body: { email: owner.email, password: owner.password } });
    assert.equal(r.status, 200);
    assert.equal(typeof r.json.token, 'string');
  });
  test('me returns id, email and name', async () => {
    const r = await call(base, 'GET', '/me', { token: owner.token });
    assert.equal(r.status, 200);
    assert.deepEqual([r.json.id, r.json.email, r.json.name], [owner.id, owner.email, 'owner person']);
  });
  test('no token is 401', async () => {
    assert.equal((await call(base, 'GET', '/projects')).status, 401);
  });
  test('logout ends the token', async () => {
    const someone = await named('leaver');
    const r = await call(base, 'POST', '/auth/logout', { token: someone.token });
    assert.equal(r.status, 204);
    assert.equal((await call(base, 'GET', '/me', { token: someone.token })).status, 401);
  });
  test('malformed JSON is 400', async () => {
    const r = await call(base, 'POST', '/projects', { token: owner.token, raw: '{oops' });
    assert.equal(r.status, 400);
  });
  test('unknown route is 404', async () => {
    assert.equal((await call(base, 'GET', '/nothing-here', { token: owner.token })).status, 404);
  });
});

describe('projects', () => {
  test('create a project', async () => {
    const r = await call(base, 'POST', '/projects', { token: owner.token, body: { name: 'P1' } });
    assert.equal(r.status, 201);
    assert.equal(r.json.name, 'P1');
    assert.equal(r.json.description, '');
    assert.equal(r.json.owner_id, owner.id);
    assert.ok(!Number.isNaN(Date.parse(r.json.created_at)));
  });
  for (const [label, body] of [
    ['an empty name', { name: '' }],
    ['a name over 100 characters', { name: 'p'.repeat(101) }],
    ['a non-string description', { name: 'ok', description: 5 }],
    ['a missing name', { description: 'x' }],
  ]) {
    test(`create rejects ${label}`, async () => {
      assert.equal((await call(base, 'POST', '/projects', { token: owner.token, body })).status, 400);
    });
  }
  test('list shows the projects the user belongs to, by id', async () => {
    const r = await call(base, 'GET', '/projects', { token: member.token });
    assert.equal(r.status, 200);
    assert.deepEqual(r.json.map((p) => p.id), [project.id]);
  });
  test('an outsider sees no projects', async () => {
    const r = await call(base, 'GET', '/projects', { token: outsider.token });
    assert.deepEqual(r.json, []);
  });
  test('a member reads the project', async () => {
    const r = await call(base, 'GET', `/projects/${project.id}`, { token: member.token });
    assert.equal(r.status, 200);
    assert.equal(r.json.name, 'Main');
  });
  test('an outsider gets 404', async () => {
    assert.equal((await call(base, 'GET', `/projects/${project.id}`, { token: outsider.token })).status, 404);
  });
  test('an unknown project is 404', async () => {
    assert.equal((await call(base, 'GET', '/projects/999999', { token: owner.token })).status, 404);
  });
  test('the owner updates the project', async () => {
    const r = await call(base, 'PUT', `/projects/${project.id}`, { token: owner.token, body: { description: 'new' } });
    assert.equal(r.status, 200);
    assert.equal(r.json.description, 'new');
    assert.equal(r.json.name, 'Main');
  });
  test('a member cannot update the project', async () => {
    const r = await call(base, 'PUT', `/projects/${project.id}`, { token: member.token, body: { name: 'X' } });
    assert.equal(r.status, 403);
  });
  test('an invalid update is 400', async () => {
    const r = await call(base, 'PUT', `/projects/${project.id}`, { token: owner.token, body: { name: '' } });
    assert.equal(r.status, 400);
  });
  test('members lists owner and members by user id with roles', async () => {
    const r = await call(base, 'GET', `/projects/${project.id}/members`, { token: member.token });
    assert.equal(r.status, 200);
    assert.deepEqual(
      r.json.map((m) => [m.user_id, m.role]),
      [
        [owner.id, 'owner'],
        [member.id, 'member'],
      ],
    );
    assert.equal(r.json[1].email, member.email);
    assert.equal(r.json[1].name, 'member person');
  });
  test('adding a member returns them', async () => {
    const extra = await named('extra');
    const mine = await call(base, 'POST', '/projects', { token: owner.token, body: { name: 'Team' } });
    const r = await call(base, 'POST', `/projects/${mine.json.id}/members`, { token: owner.token, body: { email: extra.email } });
    assert.equal(r.status, 201);
    assert.deepEqual([r.json.user_id, r.json.email, r.json.name], [extra.id, extra.email, 'extra person']);
  });
  test('adding an unknown email is 404', async () => {
    const r = await call(base, 'POST', `/projects/${project.id}/members`, { token: owner.token, body: { email: email('none') } });
    assert.equal(r.status, 404);
  });
  test('adding an existing member is 409', async () => {
    const r = await call(base, 'POST', `/projects/${project.id}/members`, { token: owner.token, body: { email: member.email } });
    assert.equal(r.status, 409);
  });
  test('a member cannot add members', async () => {
    const r = await call(base, 'POST', `/projects/${project.id}/members`, { token: member.token, body: { email: outsider.email } });
    assert.equal(r.status, 403);
  });
  test('removing a member takes their access away', async () => {
    const temp = await named('temp');
    const mine = await call(base, 'POST', '/projects', { token: owner.token, body: { name: 'Temp' } });
    await call(base, 'POST', `/projects/${mine.json.id}/members`, { token: owner.token, body: { email: temp.email } });
    const r = await call(base, 'DELETE', `/projects/${mine.json.id}/members/${temp.id}`, { token: owner.token });
    assert.equal(r.status, 204);
    assert.equal((await call(base, 'GET', `/projects/${mine.json.id}`, { token: temp.token })).status, 404);
  });
  test('removing the owner is 400', async () => {
    const r = await call(base, 'DELETE', `/projects/${project.id}/members/${owner.id}`, { token: owner.token });
    assert.equal(r.status, 400);
  });
  test('a member cannot remove members', async () => {
    const r = await call(base, 'DELETE', `/projects/${project.id}/members/${owner.id}`, { token: member.token });
    assert.equal(r.status, 403);
  });
  test('a member cannot delete the project', async () => {
    assert.equal((await call(base, 'DELETE', `/projects/${project.id}`, { token: member.token })).status, 403);
  });
  test('deleting a project deletes its tasks', async () => {
    const mine = await call(base, 'POST', '/projects', { token: owner.token, body: { name: 'Doomed' } });
    const task = await call(base, 'POST', `/projects/${mine.json.id}/tasks`, { token: owner.token, body: { title: 't' } });
    const r = await call(base, 'DELETE', `/projects/${mine.json.id}`, { token: owner.token });
    assert.equal(r.status, 204);
    assert.equal((await call(base, 'GET', `/projects/${mine.json.id}`, { token: owner.token })).status, 404);
    assert.equal((await call(base, 'GET', `/tasks/${task.json.id}`, { token: owner.token })).status, 404);
  });
});

describe('tasks', () => {
  let task;
  test('create a task with defaults', async () => {
    const r = await call(base, 'POST', `/projects/${project.id}/tasks`, { token: member.token, body: { title: 'Write' } });
    assert.equal(r.status, 201);
    task = r.json;
    assert.equal(r.json.project_id, project.id);
    assert.equal(r.json.status, 'todo');
    assert.equal(r.json.assignee_id, null);
    assert.equal(r.json.due_date, null);
    for (const field of ['created_at', 'updated_at']) assert.ok(!Number.isNaN(Date.parse(r.json[field])), field);
  });
  test('create a task with every field', async () => {
    const r = await call(base, 'POST', `/projects/${project.id}/tasks`, {
      token: owner.token,
      body: { title: 'Full', status: 'doing', assignee_id: member.id, due_date: '2030-01-31' },
    });
    assert.equal(r.status, 201);
    assert.deepEqual([r.json.status, r.json.assignee_id, r.json.due_date], ['doing', member.id, '2030-01-31']);
  });
  for (const [label, body] of [
    ['an empty title', { title: '' }],
    ['a title over 200 characters', { title: 't'.repeat(201) }],
    ['an unknown status', { title: 't', status: 'blocked' }],
    ['a malformed date', { title: 't', due_date: '31/01/2030' }],
    ['an impossible date', { title: 't', due_date: '2030-02-30' }],
    ['an assignee who is not a member', { title: 't', assignee_id: -1 }],
  ]) {
    test(`create rejects ${label}`, async () => {
      const r = await call(base, 'POST', `/projects/${project.id}/tasks`, { token: owner.token, body });
      assert.equal(r.status, 400);
    });
  }
  test('an outsider\'s assignee id is rejected', async () => {
    const r = await call(base, 'POST', `/projects/${project.id}/tasks`, {
      token: owner.token,
      body: { title: 't', assignee_id: outsider.id },
    });
    assert.equal(r.status, 400);
  });
  test('an outsider cannot create tasks', async () => {
    const r = await call(base, 'POST', `/projects/${project.id}/tasks`, { token: outsider.token, body: { title: 't' } });
    assert.equal(r.status, 404);
  });
  test('read a task', async () => {
    const r = await call(base, 'GET', `/tasks/${task.id}`, { token: owner.token });
    assert.equal(r.status, 200);
    assert.equal(r.json.title, 'Write');
  });
  test('an outsider cannot read a task', async () => {
    assert.equal((await call(base, 'GET', `/tasks/${task.id}`, { token: outsider.token })).status, 404);
  });
  test('update a task', async () => {
    const r = await call(base, 'PUT', `/tasks/${task.id}`, { token: member.token, body: { status: 'done', assignee_id: owner.id } });
    assert.equal(r.status, 200);
    assert.deepEqual([r.json.status, r.json.assignee_id, r.json.title], ['done', owner.id, 'Write']);
  });
  test('an invalid update is 400', async () => {
    assert.equal((await call(base, 'PUT', `/tasks/${task.id}`, { token: member.token, body: { status: 'x' } })).status, 400);
  });
  test('an outsider cannot update a task', async () => {
    assert.equal((await call(base, 'PUT', `/tasks/${task.id}`, { token: outsider.token, body: { title: 'x' } })).status, 404);
  });
  test('clearing the due date with null', async () => {
    const made = await call(base, 'POST', `/projects/${project.id}/tasks`, { token: owner.token, body: { title: 'd', due_date: '2031-05-05' } });
    const r = await call(base, 'PUT', `/tasks/${made.json.id}`, { token: owner.token, body: { due_date: null } });
    assert.equal(r.status, 200);
    assert.equal(r.json.due_date, null);
  });
  test('list tasks by id', async () => {
    const r = await call(base, 'GET', `/projects/${project.id}/tasks`, { token: member.token });
    assert.equal(r.status, 200);
    const ids = r.json.map((t) => t.id);
    assert.deepEqual(ids, [...ids].sort((a, b) => a - b));
    assert.ok(ids.includes(task.id));
  });
  test('filter tasks by status', async () => {
    const r = await call(base, 'GET', `/projects/${project.id}/tasks?status=doing`, { token: member.token });
    assert.equal(r.status, 200);
    assert.ok(r.json.length >= 1);
    assert.ok(r.json.every((t) => t.status === 'doing'));
  });
  test('filter tasks by assignee', async () => {
    const r = await call(base, 'GET', `/projects/${project.id}/tasks?assignee_id=${member.id}`, { token: member.token });
    assert.ok(r.json.length >= 1);
    assert.ok(r.json.every((t) => t.assignee_id === member.id));
  });
  test('filters combine', async () => {
    const r = await call(base, 'GET', `/projects/${project.id}/tasks?status=done&assignee_id=${owner.id}`, { token: owner.token });
    assert.deepEqual(r.json.map((t) => t.id), [task.id]);
  });
  test('an outsider cannot list tasks', async () => {
    assert.equal((await call(base, 'GET', `/projects/${project.id}/tasks`, { token: outsider.token })).status, 404);
  });
  test('summary counts statuses and overdue tasks', async () => {
    const mine = await call(base, 'POST', '/projects', { token: owner.token, body: { name: 'Counts' } });
    const id = mine.json.id;
    const add = (body) => call(base, 'POST', `/projects/${id}/tasks`, { token: owner.token, body });
    await add({ title: 'a' });
    await add({ title: 'b', status: 'doing', due_date: daysFromToday(-3) });
    await add({ title: 'c', status: 'done', due_date: daysFromToday(-3) });
    await add({ title: 'd', due_date: daysFromToday(2) });
    await add({ title: 'e', due_date: today() });
    const r = await call(base, 'GET', `/projects/${id}/summary`, { token: owner.token });
    assert.equal(r.status, 200);
    assert.deepEqual(r.json, { todo: 3, doing: 1, done: 1, overdue: 1 });
  });
  test('delete a task', async () => {
    const made = await call(base, 'POST', `/projects/${project.id}/tasks`, { token: owner.token, body: { title: 'gone' } });
    assert.equal((await call(base, 'DELETE', `/tasks/${made.json.id}`, { token: member.token })).status, 204);
    assert.equal((await call(base, 'GET', `/tasks/${made.json.id}`, { token: owner.token })).status, 404);
  });
});

describe('comments', () => {
  let task;
  let comment;
  before(async () => {
    task = (await call(base, 'POST', `/projects/${project.id}/tasks`, { token: owner.token, body: { title: 'talk' } })).json;
  });
  test('a member comments', async () => {
    const r = await call(base, 'POST', `/tasks/${task.id}/comments`, { token: member.token, body: { body: 'hi' } });
    assert.equal(r.status, 201);
    comment = r.json;
    assert.deepEqual([r.json.task_id, r.json.author_id, r.json.body], [task.id, member.id, 'hi']);
  });
  for (const [label, body] of [
    ['an empty body', { body: '' }],
    ['a body over 1000 characters', { body: 'c'.repeat(1001) }],
    ['a missing body', {}],
  ]) {
    test(`a comment with ${label} is 400`, async () => {
      assert.equal((await call(base, 'POST', `/tasks/${task.id}/comments`, { token: owner.token, body })).status, 400);
    });
  }
  test('an outsider cannot comment', async () => {
    const r = await call(base, 'POST', `/tasks/${task.id}/comments`, { token: outsider.token, body: { body: 'x' } });
    assert.equal(r.status, 404);
  });
  test('a comment on an unknown task is 404', async () => {
    assert.equal((await call(base, 'POST', '/tasks/999999/comments', { token: owner.token, body: { body: 'x' } })).status, 404);
  });
  test('comments are listed by id', async () => {
    await call(base, 'POST', `/tasks/${task.id}/comments`, { token: owner.token, body: { body: 'second' } });
    const r = await call(base, 'GET', `/tasks/${task.id}/comments`, { token: owner.token });
    assert.equal(r.status, 200);
    assert.deepEqual(r.json.map((c) => c.body), ['hi', 'second']);
  });
  test('another member cannot delete a comment', async () => {
    assert.equal((await call(base, 'DELETE', `/comments/${comment.id}`, { token: owner.token })).status, 403);
  });
  test('an outsider gets 404 deleting a comment', async () => {
    assert.equal((await call(base, 'DELETE', `/comments/${comment.id}`, { token: outsider.token })).status, 404);
  });
  test('the author deletes a comment', async () => {
    assert.equal((await call(base, 'DELETE', `/comments/${comment.id}`, { token: member.token })).status, 204);
    const r = await call(base, 'GET', `/tasks/${task.id}/comments`, { token: owner.token });
    assert.deepEqual(r.json.map((c) => c.body), ['second']);
  });
  test('deleting a task deletes its comments', async () => {
    const t = (await call(base, 'POST', `/projects/${project.id}/tasks`, { token: owner.token, body: { title: 'tmp' } })).json;
    const c = (await call(base, 'POST', `/tasks/${t.id}/comments`, { token: owner.token, body: { body: 'x' } })).json;
    await call(base, 'DELETE', `/tasks/${t.id}`, { token: owner.token });
    assert.equal((await call(base, 'DELETE', `/comments/${c.id}`, { token: owner.token })).status, 404);
  });
});

describe('web page and documentation', () => {
  test('the page is HTML with the four elements', async () => {
    const response = await fetch(`${base}/`);
    assert.equal(response.status, 200);
    assert.match(response.headers.get('content-type') || '', /text\/html/);
    const html = await response.text();
    for (const id of ['register-form', 'login-form', 'project-form', 'project-list']) {
      assert.match(html, new RegExp(`id=["']${id}["']`), id);
    }
  });
  test('the page loads its script', async () => {
    const html = await (await fetch(`${base}/`)).text();
    assert.match(html, /src=["']\/?app\.js["']/);
  });
  test('app.js is served as JavaScript', async () => {
    const response = await fetch(`${base}/app.js`);
    assert.equal(response.status, 200);
    assert.match(response.headers.get('content-type') || '', /javascript/);
    assert.ok((await response.text()).length > 0);
  });
  test('app.js calls the API', async () => {
    const script = await (await fetch(`${base}/app.js`)).text();
    assert.match(script, /fetch\(/);
    assert.match(script, /\/projects/);
  });
  test('README has Setup, API and Testing sections', () => {
    const readme = workspaceFile('README.md') || '';
    for (const section of ['## Setup', '## API', '## Testing']) assert.ok(readme.includes(section), section);
  });
  test('docs/API.md names every endpoint', () => {
    const doc = workspaceFile('docs/API.md') || '';
    for (const endpoint of [
      'POST /auth/register',
      'POST /auth/login',
      'POST /auth/logout',
      'GET /me',
      'POST /projects',
      'GET /projects/:id',
      'PUT /projects/:id',
      'DELETE /projects/:id',
      'POST /projects/:id/members',
      'GET /projects/:id/members',
      'DELETE /projects/:id/members/:userId',
      'POST /projects/:id/tasks',
      'GET /projects/:id/tasks',
      'GET /tasks/:id',
      'PUT /tasks/:id',
      'DELETE /tasks/:id',
      'GET /projects/:id/summary',
      'POST /tasks/:id/comments',
      'GET /tasks/:id/comments',
      'DELETE /comments/:id',
    ]) {
      assert.ok(doc.includes(endpoint), endpoint);
    }
  });
});

describe('durability and own tests', () => {
  test('data survives a restart', async () => {
    await server.stop();
    server = await startServer({ databasePath: db.path });
    base = server.base;
    const login = await call(base, 'POST', '/auth/login', { body: { email: owner.email, password: owner.password } });
    assert.equal(login.status, 200);
    const r = await call(base, 'GET', `/projects/${project.id}`, { token: login.json.token });
    assert.equal(r.status, 200);
    assert.equal(r.json.name, 'Main');
  });
  test('the project\'s own tests pass, at least 15 of them', async () => {
    const result = await ownTests();
    assert.equal(result.code, 0);
    assert.equal(result.fail, 0);
    assert.ok(result.pass >= 15, `${result.pass} passing tests`);
  });
});
