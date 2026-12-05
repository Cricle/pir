`src/txstore.js` is a partial implementation of an embeddable, dependency-free
transactional key-value store. `README.md` is the complete contract and the
source of truth.

The visible suite (`node --test`) is green, but it only exercises the happy
path. Several guarantees in `README.md` are not met. Implement the README
exactly:

```bash
node --test
```

The parts a happy-path implementation gets wrong are the ones that matter here:

- the write-ahead log: every commit appends one length-prefixed record, fsyncs
  it, and only then touches `main.json`; the WAL is truncated after that;
- crash recovery on `open()`: replay complete records, discard a torn tail,
  raise `CORRUPT_WAL` for a complete-but-malformed record, and skip records
  whose version was already applied;
- `version` bumps by exactly 1 per change-making commit, and not at all when
  every staged write is a no-op;
- `changed` is sorted and lists only keys whose committed value actually
  differs;
- staged writes stay invisible until commit, and appear all at once;
- one open transaction at a time (`TX_OPEN`), and `TX_CLOSED` after commit or
  rollback;
- key and value validation that leaves the store and WAL untouched on failure.

Keep it CommonJS, use only the Node standard library with synchronous `fs`
calls, and keep the exports `Store` and `StoreError`.
