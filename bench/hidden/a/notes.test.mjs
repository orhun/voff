// Hidden acceptance tests for tier A (bench/specs/a/spec.md). 25 tests.
import { test, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { startServer, tempDatabase, call, email, user, ownTests } from '../lib.mjs';

const db = tempDatabase();
let server;
let base;
let alice;
let bob;

before(async () => {
  server = await startServer({ databasePath: db.path });
  base = server.base;
  alice = await user(base, 'alice');
  bob = await user(base, 'bob');
});

after(async () => {
  await server?.stop();
  db.remove();
});

test('health answers ok', async () => {
  const r = await call(base, 'GET', '/health');
  assert.equal(r.status, 200);
  assert.deepEqual(r.json, { status: 'ok' });
});

test('register returns 201 with id and email, never the password', async () => {
  const address = email('reg');
  const r = await call(base, 'POST', '/auth/register', { body: { email: address, password: 'longenough' } });
  assert.equal(r.status, 201);
  assert.equal(r.json.email, address);
  assert.ok(r.json.id !== undefined);
  assert.ok(!JSON.stringify(r.json).includes('longenough'));
  assert.equal(r.json.password, undefined);
});

test('register rejects an email without @', async () => {
  const r = await call(base, 'POST', '/auth/register', { body: { email: 'nobody', password: 'longenough' } });
  assert.equal(r.status, 400);
  assert.equal(typeof r.json?.error, 'string');
});

test('register rejects a short password', async () => {
  const r = await call(base, 'POST', '/auth/register', { body: { email: email('short'), password: 'short' } });
  assert.equal(r.status, 400);
});

test('register rejects a duplicate email, case-insensitively', async () => {
  const r = await call(base, 'POST', '/auth/register', {
    body: { email: alice.email.toUpperCase(), password: 'longenough' },
  });
  assert.equal(r.status, 409);
});

test('login returns a token', async () => {
  const r = await call(base, 'POST', '/auth/login', { body: { email: alice.email, password: alice.password } });
  assert.equal(r.status, 200);
  assert.equal(typeof r.json.token, 'string');
  assert.ok(r.json.token.length > 0);
});

test('login with a wrong password is 401', async () => {
  const r = await call(base, 'POST', '/auth/login', { body: { email: alice.email, password: 'wrong password' } });
  assert.equal(r.status, 401);
});

test('login with an unknown email is 401', async () => {
  const r = await call(base, 'POST', '/auth/login', { body: { email: email('ghost'), password: 'whatever1' } });
  assert.equal(r.status, 401);
});

test('me returns the logged-in user', async () => {
  const r = await call(base, 'GET', '/me', { token: alice.token });
  assert.equal(r.status, 200);
  assert.equal(r.json.email, alice.email);
  assert.equal(r.json.id, alice.id);
});

test('a missing token is 401', async () => {
  const r = await call(base, 'GET', '/notes');
  assert.equal(r.status, 401);
});

test('an invalid token is 401', async () => {
  const r = await call(base, 'GET', '/me', { token: 'not-a-token' });
  assert.equal(r.status, 401);
});

test('create a note', async () => {
  const r = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'First', body: 'Hello' } });
  assert.equal(r.status, 201);
  assert.equal(r.json.title, 'First');
  assert.equal(r.json.body, 'Hello');
  for (const field of ['id', 'created_at', 'updated_at']) assert.ok(r.json[field] !== undefined, field);
  assert.ok(!Number.isNaN(Date.parse(r.json.created_at)));
});

test('a note body defaults to the empty string', async () => {
  const r = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'No body' } });
  assert.equal(r.status, 201);
  assert.equal(r.json.body, '');
});

test('an empty title is 400', async () => {
  const r = await call(base, 'POST', '/notes', { token: alice.token, body: { title: '' } });
  assert.equal(r.status, 400);
});

test('a title over 200 characters is 400', async () => {
  const r = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'x'.repeat(201) } });
  assert.equal(r.status, 400);
});

test('a non-string body is 400', async () => {
  const r = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'ok', body: 42 } });
  assert.equal(r.status, 400);
});

test('malformed JSON is 400', async () => {
  const r = await call(base, 'POST', '/notes', { token: alice.token, raw: '{"title": ' });
  assert.equal(r.status, 400);
});

test('list returns only the user\'s notes, by id', async () => {
  const one = await call(base, 'POST', '/notes', { token: bob.token, body: { title: 'b1' } });
  const two = await call(base, 'POST', '/notes', { token: bob.token, body: { title: 'b2' } });
  const r = await call(base, 'GET', '/notes', { token: bob.token });
  assert.equal(r.status, 200);
  assert.deepEqual(
    r.json.map((n) => n.id),
    [one.json.id, two.json.id],
  );
});

test('get a note by id', async () => {
  const made = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'Get me' } });
  const r = await call(base, 'GET', `/notes/${made.json.id}`, { token: alice.token });
  assert.equal(r.status, 200);
  assert.equal(r.json.title, 'Get me');
});

test('another user\'s note is 404', async () => {
  const made = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'Private' } });
  const read = await call(base, 'GET', `/notes/${made.json.id}`, { token: bob.token });
  assert.equal(read.status, 404);
  const change = await call(base, 'PUT', `/notes/${made.json.id}`, { token: bob.token, body: { title: 'x' } });
  assert.equal(change.status, 404);
  const remove = await call(base, 'DELETE', `/notes/${made.json.id}`, { token: bob.token });
  assert.equal(remove.status, 404);
});

test('update a note changes its fields and updated_at', async () => {
  const made = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'Old', body: 'a' } });
  await new Promise((resolve) => setTimeout(resolve, 20));
  const r = await call(base, 'PUT', `/notes/${made.json.id}`, { token: alice.token, body: { title: 'New' } });
  assert.equal(r.status, 200);
  assert.equal(r.json.title, 'New');
  assert.equal(r.json.body, 'a');
  assert.notEqual(r.json.updated_at, made.json.updated_at);
});

test('an invalid update is 400', async () => {
  const made = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'Keep' } });
  const r = await call(base, 'PUT', `/notes/${made.json.id}`, { token: alice.token, body: { title: '' } });
  assert.equal(r.status, 400);
});

test('delete a note, then it is gone', async () => {
  const made = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'Bye' } });
  const r = await call(base, 'DELETE', `/notes/${made.json.id}`, { token: alice.token });
  assert.equal(r.status, 204);
  const again = await call(base, 'GET', `/notes/${made.json.id}`, { token: alice.token });
  assert.equal(again.status, 404);
});

test('an unknown route is 404', async () => {
  const r = await call(base, 'GET', '/no-such-route', { token: alice.token });
  assert.equal(r.status, 404);
});

test('data survives a restart', async () => {
  const made = await call(base, 'POST', '/notes', { token: alice.token, body: { title: 'Durable' } });
  await server.stop();
  server = await startServer({ databasePath: db.path });
  base = server.base;
  const login = await call(base, 'POST', '/auth/login', { body: { email: alice.email, password: alice.password } });
  assert.equal(login.status, 200);
  const r = await call(base, 'GET', `/notes/${made.json.id}`, { token: login.json.token });
  assert.equal(r.status, 200);
  assert.equal(r.json.title, 'Durable');
});

test('the project\'s own tests pass, at least 5 of them', async () => {
  const result = await ownTests();
  assert.equal(result.code, 0);
  assert.equal(result.fail, 0);
  assert.ok(result.pass >= 5, `${result.pass} passing tests`);
});
