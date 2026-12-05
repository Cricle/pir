import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store, StoreError } = require('../src/txstore.js');

const dir = mkdtempSync(join(tmpdir(), 'txn-d-'));
try {
  const store = Store.open(dir);
  const tx = store.begin();
  for (const bad of [undefined, () => 1, Symbol('x')]) {
    assert.throws(() => tx.set('k', bad), (e) => e instanceof StoreError && e.code === 'INVALID_VALUE',
      `value ${String(bad)} must be rejected`);
  }
  const cyclic = {};
  cyclic.self = cyclic;
  assert.throws(() => tx.set('k', cyclic), (e) => e instanceof StoreError && e.code === 'INVALID_VALUE');

  // A rejected set() must leave the transaction open and usable.
  tx.set('good', 1);
  assert.throws(() => tx.set('bad', cyclic), (e) => e instanceof StoreError && e.code === 'INVALID_VALUE',
    'a cyclic value must be rejected at set() time');
  const result = tx.commit();
  assert.equal(result.version, 1);
  assert.deepEqual(result.changed, ['good'], 'only the valid write is committed');
  assert.equal(store.get('good'), 1);
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - unserializable values are rejected without corrupting the store');
