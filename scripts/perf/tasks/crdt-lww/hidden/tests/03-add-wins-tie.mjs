import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

// Add wins the tie: equal stamps on add and remove leave the element present.
const addFirst = new LwwSet();
addFirst.add('x', s(3, 'a'));
addFirst.remove('x', s(3, 'a'));
assert.equal(addFirst.has('x'), true, 'equal-stamp remove must not hide the element');

const removeFirst = new LwwSet();
removeFirst.remove('x', s(3, 'a'));
removeFirst.add('x', s(3, 'a'));
assert.equal(removeFirst.has('x'), true, 'equal-stamp add must keep the element present');

// A strictly greater remove stamp does hide it.
const removed = new LwwSet();
removed.add('x', s(3, 'a'));
removed.remove('x', s(4, 'a'));
assert.equal(removed.has('x'), false);

// A strictly greater add stamp restores it.
const restored = new LwwSet();
restored.add('x', s(3, 'a'));
restored.remove('x', s(4, 'a'));
restored.add('x', s(5, 'a'));
assert.equal(restored.has('x'), true);
assert.deepEqual(restored.values(), ['x']);

// Removing an element that was never added leaves it absent.
const never = new LwwSet();
never.remove('x', s(9, 'a'));
assert.equal(never.has('x'), false);
console.log('ok - add wins the equal-stamp tie, and only a strictly greater remove hides');
