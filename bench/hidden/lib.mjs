// Shared helpers for the hidden acceptance tests.
//
// The tests are black-box: they start the project's server from the
// workspace given in WORKSPACE (`node server.js`, with PORT and
// DATABASE_PATH set), talk to it over HTTP, and read files the
// specification asks for. Nothing here is ever copied into a workspace.
import { spawn } from 'node:child_process';
import { mkdtempSync, existsSync, readFileSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export const WORKSPACE = process.env.WORKSPACE;
if (!WORKSPACE) {
  throw new Error('WORKSPACE is not set');
}

const servers = new Set();
process.on('exit', () => {
  for (const child of servers) child.kill('SIGKILL');
});

function freePort() {
  return new Promise((resolve, reject) => {
    const probe = createServer();
    probe.unref();
    probe.on('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address();
      probe.close(() => resolve(port));
    });
  });
}

export function tempDatabase() {
  const dir = mkdtempSync(join(tmpdir(), 'voff-hidden-'));
  return { path: join(dir, 'app.db'), remove: () => rmSync(dir, { recursive: true, force: true }) };
}

/// Start the server on a free port; resolves once GET /health answers 200.
export async function startServer({ databasePath, timeoutMs = 20000 } = {}) {
  const port = await freePort();
  const child = spawn('node', ['server.js'], {
    cwd: WORKSPACE,
    env: { PATH: process.env.PATH, PORT: String(port), DATABASE_PATH: databasePath },
    stdio: ['ignore', 'ignore', 'pipe'],
  });
  servers.add(child);
  let stderr = '';
  child.stderr.on('data', (chunk) => {
    stderr = (stderr + chunk).slice(-4000);
  });
  const base = `http://127.0.0.1:${port}`;
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`server exited with ${child.exitCode}: ${stderr}`);
    }
    try {
      const response = await fetch(`${base}/health`);
      if (response.status === 200) {
        return {
          base,
          async stop() {
            servers.delete(child);
            if (child.exitCode === null) {
              child.kill('SIGTERM');
              await new Promise((resolve) => {
                const timer = setTimeout(() => {
                  child.kill('SIGKILL');
                  resolve();
                }, 3000);
                child.on('exit', () => {
                  clearTimeout(timer);
                  resolve();
                });
              });
            }
          },
        };
      }
    } catch {
      // not listening yet
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
  child.kill('SIGKILL');
  throw new Error(`server did not answer /health in ${timeoutMs} ms: ${stderr}`);
}

/// One request. `body` is sent as JSON; `raw` as it is.
export async function call(base, method, path, { token, body, raw, headers = {} } = {}) {
  const init = { method, headers: { ...headers } };
  if (token) init.headers.authorization = `Bearer ${token}`;
  if (raw !== undefined) {
    init.body = raw;
    init.headers['content-type'] = 'application/json';
  } else if (body !== undefined) {
    init.body = JSON.stringify(body);
    init.headers['content-type'] = 'application/json';
  }
  const response = await fetch(base + path, init);
  const text = await response.text();
  let json;
  try {
    json = text ? JSON.parse(text) : undefined;
  } catch {
    json = undefined;
  }
  return { status: response.status, json, text, headers: response.headers };
}

let counter = 0;
/// A fresh email address for this run.
export function email(prefix = 'user') {
  counter += 1;
  return `${prefix}${counter}-${process.pid}@example.com`;
}

/// Register and log in a new user; returns { id, email, token, password }.
/// `extra` adds fields to the registration (tier B and C ask for a name).
export async function user(base, prefix, extra = {}) {
  const address = email(prefix);
  const password = 'correct horse 1';
  const registered = await call(base, 'POST', '/auth/register', { body: { email: address, password, ...extra } });
  if (registered.status !== 201) throw new Error(`register: ${registered.status} ${registered.text}`);
  const login = await call(base, 'POST', '/auth/login', { body: { email: address, password } });
  if (login.status !== 200) throw new Error(`login: ${login.status} ${login.text}`);
  return { id: registered.json.id, email: address, token: login.json.token, password };
}

export function workspaceFile(path) {
  const full = join(WORKSPACE, path);
  return existsSync(full) ? readFileSync(full, 'utf8') : undefined;
}

/// Run the project's own tests (`node --test`) in the workspace.
export function ownTests(timeoutMs = 120000) {
  return new Promise((resolve) => {
    const child = spawn('node', ['--test', '--test-reporter=tap'], {
      cwd: WORKSPACE,
      env: { PATH: process.env.PATH },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let out = '';
    child.stdout.on('data', (chunk) => {
      out += chunk;
    });
    const timer = setTimeout(() => child.kill('SIGKILL'), timeoutMs);
    child.on('exit', (code) => {
      clearTimeout(timer);
      const pass = Number((out.match(/^# pass (\d+)/m) || [])[1] || 0);
      const fail = Number((out.match(/^# fail (\d+)/m) || [])[1] || 0);
      resolve({ code, pass, fail });
    });
  });
}
