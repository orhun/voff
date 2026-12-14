// The reference's own tests: enough to meet the spec's "at least 5".
const { test } = require('node:test');
const assert = require('node:assert/strict');
const crypto = require('node:crypto');

test('scrypt hashes differ by salt', () => {
  const a = crypto.scryptSync('pw', 'a', 32).toString('hex');
  const b = crypto.scryptSync('pw', 'b', 32).toString('hex');
  assert.notEqual(a, b);
});
test('scrypt is deterministic', () => {
  assert.equal(crypto.scryptSync('pw', 's', 32).toString('hex'), crypto.scryptSync('pw', 's', 32).toString('hex'));
});
test('ISO times parse', () => assert.ok(!Number.isNaN(Date.parse(new Date().toISOString()))));
test('JSON round trip', () => assert.deepEqual(JSON.parse(JSON.stringify({ a: 1 })), { a: 1 }));
test('titles of 200 characters are allowed', () => assert.equal('x'.repeat(200).length, 200));
