import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LruCache } = require('../src/lru.js');

let t = 0;
const now = () => t;
const cache = new LruCache({ capacity: 3, ttlMs: 100, now });

cache.set('k', 'v');
assert.equal(cache.get('k'), 'v');

t += 99; // still inside the ttl window
assert.equal(cache.get('k'), 'v', 'an entry must be served just before its ttl');

t += 1; // now exactly ttlMs old
assert.equal(cache.get('k'), undefined, 'an entry at ttlMs must be treated as expired');
assert.equal(cache.has('k'), false, 'has() must agree with get() after expiry');
assert.equal(cache.size, 0, 'an expired entry must not be counted');
assert.deepEqual(cache.keys(), [], 'an expired entry must not be listed');

// Expiry must free capacity rather than occupy it.
const c2 = new LruCache({ capacity: 1, ttlMs: 10, now });
c2.set('old', 1);
t += 20;
c2.set('new', 2);
assert.equal(c2.get('new'), 2);
assert.equal(c2.size, 1, 'an expired slot must be reusable');
console.log('ok - ttl expiry hides the value, frees the slot and agrees across accessors');
