import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

// The README's worked example, asserted verbatim.
const a = new LwwSet();
assert.equal(a.add('x', s(1, 'a')), true);
assert.equal(a.remove('x', s(1, 'b')), true);
assert.equal(a.has('x'), false, "remove stamp (ts 1, actor b) is greater than the add's (ts 1, actor a)");
assert.deepEqual(a.values(), []);

const b = new LwwSet();
assert.equal(b.add('x', s(5, 'a')), true);

const merged = a.merge(b);
assert.equal(merged.has('x'), true);
assert.deepEqual(merged.values(), ['x']);
assert.equal(a.has('x'), false);

// Negative timestamps are legal (ts is finite, not non-negative).
const neg = new LwwSet();
assert.equal(neg.add('x', s(-3, 'a')), true);
assert.equal(neg.has('x'), true);
assert.equal(neg.add('x', s(-4, 'a')), false);

// Fractional timestamps are legal and ordered numerically.
const frac = new LwwSet();
frac.add('x', s(1.5, 'a'));
assert.equal(frac.add('x', s(1.25, 'a')), false);
assert.equal(frac.add('x', s(1.75, 'a')), true);
console.log('ok - the documented worked example and edge stamps behave as specified');
