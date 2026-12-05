# txstore — a single-file embeddable transactional key-value store

A dependency-free, offline key-value store with **atomic multi-key
transactions**, **isolation**, and a **write-ahead log that survives an
induced crash**. This document is the complete contract and the source of
truth. Every rule is normative; where the document gives an example, the
example is binding.

## Exports

```js
const { Store, StoreError } = require('./src/txstore.js');
```

## Storage model

The store is backed by a directory containing:

```text
main.json     committed state
wal.log       append-only log of in-flight transactons
```

`main.json` is `{ "data": { "<key>": <json value> }, "version": <integer> }`.
`version` starts at `0` for an empty store and increases by **exactly 1** per
committed transaction that changed at least one key. A transaction that writes
the same value a key already holds is still a change (it bumps `version`).

Keys are non-empty strings, **ordered by JavaScript default string order**.
Values are any JSON-serializable value.

## `Store.open(dir)` → Store  (static)

Creates the directory if missing, loads `main.json` (or starts empty), and
**replays `wal.log` if it exists** (crash recovery, see below). All file writes
must be durable before the call that caused them returns.

## Transactions

```js
const store = Store.open(dir);
const tx = store.begin();
tx.set('a', 1);
tx.set('b', 2);
tx.delete('a');
const result = tx.commit();  // { version: 1, changed: ['b'] }
```

### `begin()`

Starts a transaction. Only **one** transaction may be open at a time; a second
`begin()` while another is open throws `StoreError` with code `TX_OPEN`.

### `set(key, value)` / `delete(key)`

Stage a write in the open transaction. Reads-your-writes: a `get` after a `set`
in the same transaction sees the staged value. `delete` of an absent key is
allowed and stages a tombstone.

**Validation happens at `set()` time**, not only at `commit()`: an invalid key
or value throws immediately, and the rejected write is not staged. `commit()`
re-validates everything it holds, so a state that arrived through some other
path still cannot be persisted. A throw from either call leaves the store, the
WAL and any previously staged writes untouched, and the transaction stays open
and usable.

Staging after `commit()` or `rollback()` throws `TX_CLOSED`.

### `get(key)` → value | undefined

Inside a transaction: the staged value if written, else the committed value.
Outside a transaction: the committed value.

### `commit()` → `{ version, changed }`

1. Validate the staged keys/values (see Errors).
2. If nothing was staged, `commit()` is a **no-op**: `version` is unchanged and
   `changed` is `[]`. The same holds when every staged operation is a **no-op
   write** — a `set` to the value the key already holds, or a `delete` of a key
   that is not committed. A transaction consisting only of no-op writes is a
   no-op commit: `version` is unchanged and `changed` is `[]`.
3. Otherwise: append one WAL record, fsync it, apply to in-memory state, bump
   `version` by 1, write `main.json` durably, then truncate the WAL, then close
   the transaction.

`changed` lists the staged keys, **sorted ascending**, that differ from the
committed state after the commit. A `set` to the value a key already holds, and
a `delete` of a key that is not committed, are **no-op writes**: they are not
in `changed`, and a transaction containing only no-op writes does not bump
`version` (see step 2).

A `set` that writes a key whose value is unchanged **alongside** a real change
still counts as the same single commit: `version` bumps once, and `changed`
lists only the keys whose committed value actually differs.

### `rollback()`

Discards staged writes. The committed state is unchanged; `version` is
unchanged. Closing an already-closed transaction throws `TX_CLOSED`.

## Isolation and visibility

`commit()` is all-or-nothing: a reader before the commit sees none of the
staged writes, and after it sees all of them. Concurrent reader instances
(`Store.open` on the same directory in the same process) observe either the
pre-commit or the post-commit state, never a mixture. Implement this by
applying the staged batch as one in-memory swap **after** the WAL record is
durable.

## Crash recovery (this is the hard part)

`wal.log` is a sequence of **length-prefixed** records:

```text
"<byte-length>\n<json>\n"        // byte-length of <json> in UTF-8, decimal
```

A record's JSON is `{ "version": <int>, "ops": [ {"op":"set"|"del", "key":..., "value":...}, ... ] }`.

Recovery on `open()`:

- Replay every **complete** record in order.
- A record whose bytes are incomplete (a torn tail) is **discarded**, and the
  WAL is truncated to the last complete record. A truncated tail must not throw.
- A record whose JSON is present and complete but **not a valid record** (bad
  JSON, wrong shape) throws `StoreError` with code `CORRUPT_WAL` — a complete
  but garbled record is a real error, not a torn tail.
- Replay is idempotent: replaying the same WAL twice must produce the same
  state (the recovered `version` equals the highest replayed record version
  plus the persisted `main.json` version rules below).

If a WAL record's version is **not** greater than `main.json`'s version, it was
already applied (crash between writing `main.json` and truncating the WAL):
**skip it** without error.

After replay the store is writable and its `main.json` reflects the recovered
state.

## Errors

`class StoreError extends Error` with `.code` one of:

```text
TX_OPEN          // begin() while a transaction is open
TX_CLOSED        // staging/committing a closed transaction
INVALID_KEY      // key is not a non-empty string
INVALID_VALUE    // value is not JSON-serializable (functions, undefined, cycles)
CORRUPT_WAL      // a complete but malformed WAL record
IO_ERROR         // underlying filesystem failure
```

`.name` is `'StoreError'`. A validation error thrown by `commit()` must leave
the store and the WAL **unchanged** and must not close the transaction (the
caller can fix and retry).

## Worked example

```js
const s = Store.open(dir);
const tx = s.begin();
tx.set('x', 1);
tx.set('y', 2);
tx.set('y', 2);              // staged again with the same value
assert.equal(tx.commit().changed.join(','), 'x,y');  // both keys are new
assert.equal(s.get('x'), 1);
const tx2 = s.begin();
tx2.set('x', 1);             // already holds this value
tx2.set('z', 9);
assert.deepEqual(tx2.commit().changed, ['z']);       // x is unchanged
const tx3 = s.begin();
tx3.delete('x');
tx3.delete('missing');       // allowed, not a change
assert.deepEqual(tx3.commit().changed, ['x']);
```

## Invariants the tests will check

- `version` increases by exactly 1 per change-making commit, never on a no-op.
- `changed` is sorted and excludes keys whose value did not change.
- Writes are invisible until commit, and all visible at once.
- A torn WAL tail is discarded; a garbled complete record raises `CORRUPT_WAL`.
- Replay is idempotent and skips already-applied versions.
- A `commit()` validation failure leaves both the store and the WAL untouched
  and keeps the transaction open.

## Dependency rules

- CommonJS, Node standard library only (use `fs`, `path`), no `npm install`,
  no network.
- Keep the exports `Store` and `StoreError` exactly as documented.
- Use synchronous `fs` calls; the tests do not test async behaviour.
