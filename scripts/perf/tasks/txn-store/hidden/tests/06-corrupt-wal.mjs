import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

const require = createRequire(import.meta.url);
const { Store, StoreError } = require('../src/txstore.js');

function record(version, ops) {
  const body = JSON.stringify({ version, ops });
  return `${Buffer.byteLength(body, 'utf8')}\n${body}\n`;
}

const dir = mkdtempSync(join(tmpdir(), 'txn-f-'));
try {
  // Establish a valid store at version 1.
  const store = Store.open(dir);
  const tx = store.begin();
  tx.set('base', 1);
  tx.commit();

  // A COMPLETE record whose body is not valid JSON must raise CORRUPT_WAL.
  // A complete-but-garbled record is a real error, not a torn tail.
  const garbage = 'not json at all';
  writeFileSync(join(dir, 'wal.log'), `${Buffer.byteLength(garbage, 'utf8')}\n${garbage}\n`);
  assert.throws(() => Store.open(dir), (error) => error instanceof StoreError && error.code === 'CORRUPT_WAL',
    'a complete malformed record must raise CORRUPT_WAL');

  // A complete record with the wrong shape also raises CORRUPT_WAL.
  const wrongShape = JSON.stringify({ version: 2, ops: 'nope' });
  writeFileSync(join(dir, 'wal.log'), `${Buffer.byteLength(wrongShape, 'utf8')}\n${wrongShape}\n`);
  assert.throws(() => Store.open(dir), (e) => e instanceof StoreError && e.code === 'CORRUPT_WAL');

  // A record whose version is already applied is skipped without error.
  writeFileSync(join(dir, 'wal.log'), record(1, [{ op: 'set', key: 'base', value: 1 }]));
  const reopened = Store.open(dir);
  assert.equal(reopened.version, 1, 'an already-applied version must be skipped');
  assert.equal(reopened.get('base'), 1);
} finally {
  rmSync(dir, { recursive: true, force: true });
}
console.log('ok - a complete but malformed record raises CORRUPT_WAL; an applied version is skipped');
