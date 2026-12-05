import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet, LwwError } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

function expectCode(fn, code, label) {
  let error;
  try { fn(); } catch (caught) { error = caught; }
  assert.ok(error, `${label}: expected LwwError, nothing was thrown`);
  assert.equal(error.name, 'LwwError', `${label}: name`);
  assert.equal(error.code, code, `${label}: code (${error.code}: ${error.message})`);
}

const set = new LwwSet();

// Stamp validation.
for (const bad of [null, undefined, 5, 'x', [], {}, { ts: 'nope', actor: 'a' },
  { ts: 1 }, { ts: 1, actor: '' }, { ts: 1, actor: 5 }, { ts: Infinity, actor: 'a' },
  { ts: NaN, actor: 'a' }]) {
  expectCode(() => set.add('x', bad), 'INVALID_STAMP', `add stamp ${JSON.stringify(bad)}`);
  expectCode(() => set.remove('x', bad), 'INVALID_STAMP', `remove stamp ${JSON.stringify(bad)}`);
}

// Element validation.
for (const bad of ['', null, undefined, 5, {}, []]) {
  expectCode(() => set.add(bad, s(1, 'a')), 'INVALID_ELEMENT', `add element ${JSON.stringify(bad)}`);
  expectCode(() => set.remove(bad, s(1, 'a')), 'INVALID_ELEMENT', `remove element ${JSON.stringify(bad)}`);
  expectCode(() => set.has(bad), 'INVALID_ELEMENT', `has element ${JSON.stringify(bad)}`);
}

// fromJSON structural validation.
for (const bad of [null, undefined, 5, 'x', [], {}, { adds: null, removes: {} },
  { adds: 'nope', removes: {} }, { adds: {}, removes: 5 }]) {
  expectCode(() => LwwSet.fromJSON(bad), 'INVALID_STATE', `fromJSON ${JSON.stringify(bad)}`);
}
// A structurally valid state whose stamp is malformed is a STAMP error.
for (const bad of [{ adds: { x: { ts: 'nope', actor: 'a' } }, removes: {} },
  { adds: { x: 5 }, removes: {} },
  { adds: {}, removes: { x: { ts: 1, actor: '' } } }]) {
  expectCode(() => LwwSet.fromJSON(bad), 'INVALID_STAMP', `fromJSON stamp ${JSON.stringify(bad)}`);
}

// A throw must leave the replica unchanged.
const pristine = new LwwSet();
pristine.add('kept', s(1, 'a'));
const before = JSON.stringify(pristine.toJSON());
assert.throws(() => pristine.add('kept', { ts: 'bad', actor: 'a' }), LwwError);
assert.throws(() => pristine.add('', s(2, 'a')), LwwError);
assert.equal(JSON.stringify(pristine.toJSON()), before, 'a rejected call must not mutate the replica');
assert.deepEqual(pristine.values(), ['kept']);
console.log('ok - invalid stamps/elements/state throw LwwError and leave the replica unchanged');
