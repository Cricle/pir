import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LruCache } = require('../src/lru.js');

let t = 0;
const now = () => t;
const cache = new LruCache({ capacity: 2, ttlMs: 100, now });

// A stale entry found during eviction must not count as a live key, and must
// not be the reason a valid entry gets dropped.
cache.set('stale', 'x');
t += 150;
cache.set('live1', 1);   // capacity 2: 'stale' is expired but still in the map
cache.set('live2', 2);
assert.equal(cache.size, 2, 'expired entries must not occupy capacity');
assert.equal(cache.get('live1'), 1);
assert.equal(cache.get('live2'), 2);
assert.equal(cache.get('stale'), undefined);

// Refreshing an entry must not change its recency relative to a newer write.
const c2 = new LruCache({ capacity: 2, now });
c2.set('p', 1);
c2.set('q', 2);
c2.get('p');        // p now most recent
c2.set('r', 3);     // evicts q
assert.equal(c2.get('p'), 1);
assert.equal(c2.get('q'), undefined);

// Deleting and re-adding moves the key to the most-recent end.
const c3 = new LruCache({ capacity: 2, now });
c3.set('m', 1);
c3.set('n', 2);
c3.delete('m');
c3.set('m', 9);
c3.set('o', 3);     // evicts n
assert.equal(c3.get('m'), 9);
assert.equal(c3.get('n'), undefined);
console.log('ok - expiry and recency interact correctly under eviction pressure');
