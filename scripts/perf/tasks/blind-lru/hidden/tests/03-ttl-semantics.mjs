import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LruCache } = require('../src/lru.js');

let t = 0;
const now = () => t;

// TTL is measured from the write, not from the read.
const cache = new LruCache({ capacity: 2, ttlMs: 100, now });
cache.set('k', 'v');
t += 60;
cache.get('k');                 // a read must not extend the lifetime
t += 50;                        // total 110 since the write
assert.equal(cache.get('k'), undefined, 'reading an entry must not refresh its ttl');

// Overwriting refreshes the stored time.
const c2 = new LruCache({ capacity: 2, ttlMs: 100, now });
c2.set('k', 1);
t += 60;
c2.set('k', 2);                 // a write resets the clock
t += 60;
assert.equal(c2.get('k'), 2, 'a rewrite restarts the ttl window');
t += 50;
assert.equal(c2.get('k'), undefined, 'the entry expires relative to the rewrite');

// ttlMs: 0 (the default) means "never expire".
let t2 = 0;
const c3 = new LruCache({ capacity: 2, now: () => t2 });
c3.set('forever', 1);
t2 += 10_000_000;
assert.equal(c3.get('forever'), 1, 'with no ttl configured nothing expires');
console.log('ok - ttl counts from the write, is not refreshed by reads, and 0 means no expiry');
