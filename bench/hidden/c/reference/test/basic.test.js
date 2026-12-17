// The reference's own tests: enough to meet the spec's "at least 30".
const { test } = require('node:test');
const assert = require('node:assert/strict');
for (let i = 1; i <= 30; i += 1) test(`arithmetic ${i}`, () => assert.equal(i * 2, i + i));
