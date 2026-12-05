import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

const set = new LwwSet();
set.add('a', s(1, 'x'));
set.add('b', s(2, 'y'));
set.remove('b', s(3, 'y'));
set.remove('c', s(4, 'z'));

const json = set.toJSON();
assert.deepEqual(Object.keys(json).sort(), ['adds', 'removes']);
assert.deepEqual(json.adds, { a: { ts: 1, actor: 'x' }, b: { ts: 2, actor: 'y' } });
assert.deepEqual(json.removes, { b: { ts: 3, actor: 'y' }, c: { ts: 4, actor: 'z' } });

// Stability: serializing twice is deep-equal.
assert.deepEqual(set.toJSON(), json);

// Round trip preserves values() exactly, and re-serializes identically.
const revived = LwwSet.fromJSON(json);
assert.deepEqual(revived.values(), set.values());
assert.deepEqual(revived.toJSON(), json);

// fromJSON must not require sorted keys.
const shuffled = {
  removes: { c: { ts: 4, actor: 'z' }, b: { ts: 3, actor: 'y' } },
  adds: { b: { ts: 2, actor: 'y' }, a: { ts: 1, actor: 'x' } },
};
assert.deepEqual(LwwSet.fromJSON(shuffled).values(), set.values());
console.log('ok - toJSON/fromJSON round-trip is stable and order-independent');
