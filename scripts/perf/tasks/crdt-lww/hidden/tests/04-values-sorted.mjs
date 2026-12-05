import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

// values() must be sorted ascending by default string order, deterministically.
const set = new LwwSet();
for (const element of ['zeta', 'Alpha', 'beta', '10', '2', 'a b', 'a']) {
  set.add(element, s(1, 'a'));
}
const once = set.values();
assert.deepEqual(once, ['10', '2', 'Alpha', 'a', 'a b', 'beta', 'zeta']);
assert.deepEqual(set.values(), once, 'values() must be stable across calls');
assert.deepEqual([...once], [...once].slice().sort(), 'result must be in sorted order');

// Two replicas holding the same records must return identical arrays.
const copy = new LwwSet();
for (const element of ['zeta', 'Alpha', 'beta', '10', '2', 'a b', 'a'].reverse()) {
  copy.add(element, s(1, 'a'));
}
assert.deepEqual(copy.values(), once, 'insertion order must not affect the output');
console.log('ok - values() is sorted and deterministic regardless of insertion order');
