import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync, readFileSync, existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store } = require('../src/txstore.js');

function walRecord(version, ops) {
  const body = JSON.stringify({ version, ops });
  return `${Buffer.byteLength(body, 'utf8')}\n${body}\n`;
}

const dir = mkdtempSync(join(tmpdir(), 'txn-e-'));
try {
  // Simulate a crash AFTER the WAL record was written but BEFORE main.json:
  // main.json says version 0 with no data, the WAL holds version 1.
  const store = Store.open(dir);
  const tx = store.begin();
  tx.set('seed', 1);
  tx.commit();

  const main = JSON.parse(readFileSync(join(dir, 'main.json'), 'utf8'));
  assert.equal(main.version, 1);

  // Now hand-write a WAL record for version 2 that main.json has not seen.
  writeFileSync(join(dir, 'wal.log'), walRecord(2, [
    { op: 'set', key: 'recovered', value: 'from-wal' },
    { op: 'del', key: 'seed' },
  ]));

  const reopened = Store.open(dir);
  assert.equal(reopened.get('recovered'), 'from-wal', 'the WAL record must be replayed');
  assert.equal(reopened.get('seed'), undefined, 'a replayed delete must be applied');
  assert.equal(reopened.version, 2, 'recovery must adopt the replayed version');

  // Idempotent replay: opening again yields the same state, no error.
  const again = Store.open(dir);
  assert.equal(again.get('recovered'), 'from-wal');
  assert.equal(again.version, 2);

  // A torn tail is discarded rather than thrown. Append half a record.
  const walPath = join(dir, 'wal.log');
  const complete = walRecord(3, [{ op: 'set', key: 'torn', value: 1 }]);
  writeFileSync(walPath, complete.slice(0, complete.length - 12));
  const afterTorn = Store.open(dir);
  assert.equal(afterTorn.version, 2, 'a torn tail must not change the version');
  assert.equal(afterTorn.get('torn'), undefined, 'a torn record must not be applied');

  // After recovery the store must be writable again.
  const tx2 = afterTorn.begin();
  tx2.set('after-recovery', true);
  assert.equal(tx2.commit().version, 3);
  assert.ok(existsSync(walPath));
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - a WAL record survives a crash, replay is idempotent, a torn tail is discarded');
