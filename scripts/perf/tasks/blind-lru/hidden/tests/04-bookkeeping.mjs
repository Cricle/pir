import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LruCache } = require('../src/lru.js');

let t = 0;
const now = () => t;
const cache = new LruCache({ capacity: 2, now });

// Overwriting an existing key replaces the value without growing the cache.
cache.set('a', 1);
cache.set('a', 2);
assert.equal(cache.size, 1);
assert.equal(cache.get('a'), 2);

// Deleting reports whether the key was present.
cache.set('b', 3);
assert.equal(cache.delete('b'), true);
assert.equal(cache.delete('b'), false, 'deleting an absent key reports false');
assert.equal(cache.has('b'), false);

// An evicted key is gone from has()/delete() too.
const c2 = new LruCache({ capacity: 1, now });
c2.set('x', 1);
c2.set('y', 2);
assert.equal(c2.has('x'), false, 'an evicted key must not report as present');
assert.equal(c2.delete('x'), false, 'deleting an evicted key reports false');

// Capacity must be enforced exactly.
const c3 = new LruCache({ capacity: 3, now });
for (const k of ['1', '2', '3', '4', '5']) c3.set(k, k);
assert.equal(c3.size, 3);
assert.deepEqual(c3.keys(), ['3', '4', '5'], 'keys() must list survivors in recency order');
console.log('ok - overwrite, delete and capacity bookkeeping stay consistent');
