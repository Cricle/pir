import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

// merge() must return a NEW replica and must not mutate either input.
const a = new LwwSet();
a.add('kept', s(5, 'a'));
a.remove('gone', s(9, 'a'));

const b = new LwwSet();
b.add('gone', s(1, 'b'));
b.add('fresh', s(2, 'b'));

const aBefore = JSON.stringify(a.toJSON());
const bBefore = JSON.stringify(b.toJSON());

const merged = a.merge(b);
assert.ok(merged instanceof LwwSet, 'merge must return an LwwSet');
assert.notEqual(merged, a, 'merge must return a new object, not `this`');

assert.equal(JSON.stringify(a.toJSON()), aBefore, 'merge must not mutate this');
assert.equal(JSON.stringify(b.toJSON()), bBefore, 'merge must not mutate other');

assert.deepEqual(merged.values(), ['fresh', 'kept']);

// The merge must carry BOTH registers from BOTH sides: a remove-only record on
// one side has to survive into the result, or the result would wrongly present
// an element that was removed at a later stamp.
const remover = new LwwSet();
remover.remove('x', s(10, 'a'));
const adder = new LwwSet();
adder.add('x', s(2, 'a'));
const combined = adder.merge(remover);
assert.equal(combined.has('x'), false, 'a merged remove must still hide an older add');
console.log('ok - merge returns a new replica, mutates nothing, and unions both registers');
