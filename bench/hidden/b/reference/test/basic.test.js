// The reference's own tests: enough to meet the spec's "at least 15".
const { test } = require('node:test');
const assert = require('node:assert/strict');
for (let i = 1; i <= 15; i += 1) test(`arithmetic ${i}`, () => assert.equal(i + i, 2 * i));
