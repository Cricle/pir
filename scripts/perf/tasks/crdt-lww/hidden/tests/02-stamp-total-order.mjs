import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

// Equal ts: the lexicographically greater actor is the greater stamp. The
// fixture ignores `actor`, so it cannot tell the two apart.
for (const [low, high] of [['a', 'b'], ['a', 'z'], ['m', 'n']]) {
  // A greater-actor add beats the lower-actor add that is already recorded.
  const upgraded = new LwwSet();
  assert.equal(upgraded.add('x', s(1, low)), true);
  assert.equal(upgraded.add('x', s(1, high)), true, `${low}/${high}: higher actor at equal ts must be accepted`);

  // The same pair in the other order: the lower actor is a no-op.
  const rejected = new LwwSet();
  assert.equal(rejected.add('x', s(1, high)), true);
  assert.equal(rejected.add('x', s(1, low)), false, `${low}/${high}: lower actor at equal ts must be rejected`);

  // A greater-actor remove outranks the lower-actor add at the same ts, so it
  // hides the element; the reverse does not.
  const hidden = new LwwSet();
  hidden.add('x', s(2, low));
  hidden.remove('x', s(2, high));
  assert.equal(hidden.has('x'), false, `${low}/${high}: greater-actor remove must hide`);

  const survives = new LwwSet();
  survives.add('x', s(2, high));
  survives.remove('x', s(2, low));
  assert.equal(survives.has('x'), true, `${low}/${high}: lower-actor remove must not hide`);

  // Arrival order must not change either verdict.
  const hiddenFirst = new LwwSet();
  hiddenFirst.remove('x', s(2, high));
  hiddenFirst.add('x', s(2, low));
  assert.equal(hiddenFirst.has('x'), false, `${low}/${high}: order independence`);
}

// ts dominates actor: any higher ts wins regardless of actor.
const byTs = new LwwSet();
assert.equal(byTs.add('x', s(5, 'a')), true);
assert.equal(byTs.add('x', s(6, 'a')), true, 'higher ts must be accepted');
assert.equal(byTs.add('x', s(5, 'z')), false, 'higher actor at a lower ts must be rejected');
console.log('ok - equal-ts stamps are ordered by actor, not by arrival order');
