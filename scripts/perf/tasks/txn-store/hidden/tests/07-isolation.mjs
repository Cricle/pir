import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store } = require('../src/txstore.js');

const dir = mkdtempSync(join(tmpdir(), 'txn-g-'));
try {
  const store = Store.open(dir);

  // A second instance on the same directory observes the committed state.
  const tx = store.begin();
  tx.set('shared', 'v1');
  tx.commit();

  const reader = Store.open(dir);
  assert.equal(reader.get('shared'), 'v1', 'a second instance sees committed data');

  // Staged-but-uncommitted writes must not be visible to another instance.
  const tx2 = store.begin();
  tx2.set('pending', 'not-yet');
  assert.equal(reader.get('pending'), undefined, 'an uncommitted write must be invisible elsewhere');
  tx2.commit();
  const reader2 = Store.open(dir);
  assert.equal(reader2.get('pending'), 'not-yet', 'after commit a fresh instance sees it');

  // Data persists across a full close/reopen cycle, including nested values.
  const tx3 = store.begin();
  tx3.set('deep', { list: [1, { two: 2 }], flag: false, nil: null });
  tx3.commit();
  const reopened = Store.open(dir);
  assert.deepEqual(reopened.get('deep'), { list: [1, { two: 2 }], flag: false, nil: null });
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - uncommitted writes are invisible to other instances and committed data persists');
