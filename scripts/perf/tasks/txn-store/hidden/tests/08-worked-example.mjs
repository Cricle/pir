import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store } = require('../src/txstore.js');

const dir = mkdtempSync(join(tmpdir(), 'txn-h-'));
try {
  const store = Store.open(dir);

  // The README's worked example, asserted verbatim.
  const tx = store.begin();
  tx.set('x', 1);
  tx.set('y', 2);
  tx.set('y', 2); // staged again with the same value; both keys are new
  assert.equal(tx.commit().changed.join(','), 'x,y');
  assert.equal(store.get('x'), 1);

  const tx2 = store.begin();
  tx2.set('x', 1); // already holds this value
  tx2.set('z', 9);
  assert.deepEqual(tx2.commit().changed, ['z']);

  const tx3 = store.begin();
  tx3.delete('x');
  tx3.delete('missing'); // allowed, not a change
  assert.deepEqual(tx3.commit().changed, ['x']);

  // Empty store version starts at 0.
  const freshDir = mkdtempSync(join(tmpdir(), 'txn-h2-'));
  try {
    const fresh = Store.open(freshDir);
    assert.deepEqual(fresh.begin().commit(), { version: 0, changed: [] });
  } finally {
    rmSync(freshDir, { recursive: true, force: true });
  }
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - the documented worked example behaves exactly as written');
