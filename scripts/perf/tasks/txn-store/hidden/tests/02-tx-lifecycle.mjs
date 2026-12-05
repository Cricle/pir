import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store, StoreError } = require('../src/txstore.js');

const dir = mkdtempSync(join(tmpdir(), 'txn-b-'));
try {
  const store = Store.open(dir);
  const first = store.begin();
  assert.throws(() => store.begin(), (error) => error instanceof StoreError && error.code === 'TX_OPEN',
    'a second begin() while one is open must throw TX_OPEN');
  first.rollback();

  // Reads-your-writes, including delete visibility.
  let tx = store.begin();
  tx.set('k', 'v');
  assert.equal(tx.get('k'), 'v');
  assert.equal(store.get('k'), 'v', 'a reader in the same instance sees the staged value');
  tx.rollback();
  assert.equal(store.get('k'), undefined, 'rollback discards the staged write');

  // Staging after close throws TX_CLOSED.
  tx = store.begin();
  tx.set('x', 1);
  tx.commit();
  assert.throws(() => tx.set('y', 2), (e) => e instanceof StoreError && e.code === 'TX_CLOSED');
  assert.throws(() => tx.commit(), (e) => e instanceof StoreError && e.code === 'TX_CLOSED');
  assert.throws(() => tx.rollback(), (e) => e instanceof StoreError && e.code === 'TX_CLOSED');

  // delete of an absent key is allowed and is not a change.
  tx = store.begin();
  tx.delete('never-existed');
  const result = tx.commit();
  assert.deepEqual(result.changed, []);
  assert.equal(result.version, 1, 'a delete of an absent key is a no-op commit');

  // Keys are validated.
  tx = store.begin();
  for (const bad of ['', null, undefined, 5]) {
    assert.throws(() => tx.set(bad, 1), (e) => e instanceof StoreError && e.code === 'INVALID_KEY',
      `set key ${JSON.stringify(bad)}`);
  }
  tx.rollback();
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - one transaction at a time, reads-your-writes, closed-transaction guards');
