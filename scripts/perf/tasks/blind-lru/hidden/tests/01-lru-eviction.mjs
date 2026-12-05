import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LruCache } = require('../src/lru.js');

const now = () => 0;

// Reading 'a' makes it most recent, so 'b' must be the eviction victim.
{
  const cache = new LruCache({ capacity: 2, now });
  cache.set('a', 1);
  cache.set('b', 2);
  assert.equal(cache.get('a'), 1);      // 'a' becomes most recent; 'b' is coldest
  cache.set('c', 3);
  assert.equal(cache.get('a'), 1, 'the most recently used key must survive');
  assert.equal(cache.get('b'), undefined, 'the least recently used key must be evicted');
  assert.equal(cache.size, 2);
}

// A set() of an existing key also refreshes recency.
{
  const cache = new LruCache({ capacity: 2, now });
  cache.set('x', 1);
  cache.set('y', 2);
  cache.set('x', 10);                   // 'x' becomes most recent
  cache.set('z', 3);                    // must evict 'y', not 'x'
  assert.equal(cache.get('x'), 10, 'a re-set key becomes most recent');
  assert.equal(cache.get('y'), undefined, 'the untouched key is the victim');
}

// Several reads in a row: only the untouched key is ever evicted.
{
  const cache = new LruCache({ capacity: 3, now });
  for (const k of ['p', 'q', 'r']) cache.set(k, k);
  cache.get('p');
  cache.get('q');
  cache.get('r');                       // order of recency: p, q, r
  cache.set('s', 'S');                  // evicts p
  assert.equal(cache.get('p'), undefined, 'p was the oldest touch');
  assert.equal(cache.get('q'), 'q');
  assert.equal(cache.get('r'), 'r');
  assert.equal(cache.get('s'), 'S');
}
console.log('ok - eviction always removes the least recently used key');
