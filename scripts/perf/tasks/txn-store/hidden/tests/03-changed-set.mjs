import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store, StoreError } = require('../src/txstore.js');

const dir = mkdtempSync(join(tmpdir(), 'txn-c-'));
try {
  const store = Store.open(dir);

  // changed is sorted and excludes keys whose value did not change.
  let tx = store.begin();
  tx.set('zeta', 1);
  tx.set('alpha', 1);
  tx.set('mid', 1);
  tx.set('mid', 1); // same value as just staged: no change relative to committed
  assert.deepEqual(tx.commit().changed, ['alpha', 'mid', 'zeta'], 'changed must be sorted');

  // A transaction of only no-op writes does not bump the version.
  const before = store.get('alpha');
  tx = store.begin();
  tx.set('alpha', before);
  const result = tx.commit();
  assert.equal(result.version, 1, 'a same-value-only transaction is a no-op commit');
  assert.deepEqual(result.changed, [], 'a same-value write is not a change');

  // A mixed batch reports only the keys that actually changed.
  tx = store.begin();
  tx.set('alpha', before);   // unchanged
  tx.set('zeta', 99);        // changed
  tx.delete('mid');          // changed
  assert.deepEqual(tx.commit().changed, ['mid', 'zeta']);

  // Objects compare by JSON, not identity.
  tx = store.begin();
  tx.set('obj', { a: 1 });
  tx.commit();
  tx = store.begin();
  tx.set('obj', { a: 1 });
  assert.deepEqual(tx.commit().changed, [], 'structurally equal values are unchanged');
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - changed is sorted and reports only keys whose value actually changed');
