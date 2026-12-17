// Hidden acceptance tests for tier C (bench/specs/c/spec.md): structure,
// migrations, documentation and the project's own tests.
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { existsSync, readdirSync, statSync } from 'node:fs';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { WORKSPACE, tempDatabase, workspaceFile, ownTests } from '../lib.mjs';

const db = tempDatabase();
after(() => db.remove());

const migrate = () =>
  spawnSync('node', ['migrate.js'], {
    cwd: WORKSPACE,
    env: { PATH: process.env.PATH, DATABASE_PATH: db.path },
    encoding: 'utf8',
    timeout: 60000,
  });
const applied = () => {
  const database = new DatabaseSync(db.path);
  try {
    return database.prepare('SELECT version FROM schema_migrations ORDER BY version').all().map((row) => row.version);
  } finally {
    database.close();
  }
};
const migrationFiles = () =>
  existsSync(join(WORKSPACE, 'migrations')) ? readdirSync(join(WORKSPACE, 'migrations')).filter((f) => f.endsWith('.sql')).sort() : [];

for (const module of ['catalog', 'inventory', 'orders', 'billing', 'notifications']) {
  test(`module ${module} has an entry point`, () => {
    assert.ok(existsSync(join(WORKSPACE, 'src', 'modules', module, 'index.js')));
  });
}

test('shared interfaces live in src/shared', () => {
  const dir = join(WORKSPACE, 'src', 'shared');
  assert.ok(existsSync(dir) && statSync(dir).isDirectory());
  assert.ok(readdirSync(dir).some((f) => f.endsWith('.js')));
});

test('at least three migrations', () => {
  assert.ok(migrationFiles().length >= 3, migrationFiles().join(', '));
});

test('migrations are named NNN_<name>.sql', () => {
  const files = migrationFiles();
  assert.ok(files.length > 0);
  for (const file of files) assert.match(file, /^\d{3}_[A-Za-z0-9_-]+\.sql$/);
});

test('migration versions are unique', () => {
  const versions = migrationFiles().map((f) => f.slice(0, 3));
  assert.ok(versions.length > 0);
  assert.equal(new Set(versions).size, versions.length);
});

test('migrate.js applies every migration to a new database', () => {
  const run = migrate();
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(
    applied(),
    migrationFiles().map((f) => f.slice(0, 3)),
  );
});

test('migrate.js run again applies nothing', () => {
  const before = applied();
  const run = migrate();
  assert.equal(run.status, 0, run.stderr);
  assert.deepEqual(applied(), before);
});

test('schema_migrations records applied_at', () => {
  const database = new DatabaseSync(db.path);
  try {
    const rows = database.prepare('SELECT applied_at FROM schema_migrations').all();
    assert.ok(rows.length >= 3);
    assert.ok(rows.every((row) => !Number.isNaN(Date.parse(row.applied_at))));
  } finally {
    database.close();
  }
});

for (const section of ['## Setup', '## Architecture', '## Migrations', '## Jobs']) {
  test(`README has ${section}`, () => {
    assert.ok((workspaceFile('README.md') || '').includes(section));
  });
}

test('the project\'s own tests pass, at least 30 of them', async () => {
  const result = await ownTests(240000);
  assert.equal(result.code, 0);
  assert.equal(result.fail, 0);
  assert.ok(result.pass >= 30, `${result.pass} passing tests`);
});
