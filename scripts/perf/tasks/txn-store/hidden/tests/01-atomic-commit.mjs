import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store } = require('../src/txstore.js');

const dir = mkdtempSync(join(tmpdir(), 'txn-a-'));
try {
  const store = Store.open(dir);
  const tx = store.begin();
  tx.set('a', 1);
  tx.set('b', { nested: [1, 2, 3] });
  const result = tx.commit();
  assert.equal(result.version, 1);
  assert.deepEqual(result.changed, ['a', 'b']);
  assert.equal(store.get('a'), 1);
  assert.deepEqual(store.get('b'), { nested: [1, 2, 3] });

  // A second commit bumps the version by exactly one more.
  const tx2 = store.begin();
  tx2.set('c', true);
  assert.equal(tx2.commit().version, 2);

  // Rollback leaves the committed state and version alone.
  const before = store.get('a');
  const tx3 = store.begin();
  tx3.set('a', 'changed');
  tx3.rollback();
  assert.equal(store.get('a'), before);
  const tx4 = store.begin();
  assert.equal(tx4.commit().version, 2, 'a rolled back transaction must not bump the version');
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - a batch commits atomically and bumps the version exactly once');
