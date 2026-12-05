import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet, LwwError } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

const set = new LwwSet();
assert.equal(set.add('x', s(1, 'a')), true);
assert.equal(set.has('x'), true);
assert.deepEqual(set.values(), ['x']);
assert.equal(set.has('nope'), false);
console.log('ok - add makes an element present and an unknown element is absent');
