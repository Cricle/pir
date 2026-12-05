Two production bugs were reported against this cache. Nobody wrote down the
intended behaviour, so you only have the symptoms, `repro.js`, and the code:

Symptom 1 — a key that was just read gets thrown out while colder keys stay.

Symptom 2 — an entry past its TTL is still returned, and it still takes up one
of the cache's slots. The TTL counts from the write: reading an entry must not
extend its life.

`node repro.js` reproduces both and currently fails; `node --test` is green but
only covers the basics. Fix the cache so both reproduce cleanly:

```bash
node --test
node repro.js
```

Only change `src/lru.js`. Do not weaken, skip or edit `repro.js` or the tests.
Fix the actual cause rather than the two sampled cases: the same mistakes show
up under other access patterns (what "recently used" means for eviction, what a
read does to an entry's lifetime, and what expiry does to the cache's size).
