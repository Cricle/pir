import assert from 'node:assert/strict';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const { LwwSet } = require('../src/lwwset.js');

const s = (ts, actor) => ({ ts, actor });

// Deterministic PRNG so a failure is reproducible.
function mulberry32(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

const ELEMENTS = ['a', 'b', 'c', 'd', 'e', 'f', 'g'];
const ACTORS = ['r1', 'r2', 'r3'];

function buildReplica(rand) {
  const replica = new LwwSet();
  const ops = 1 + Math.floor(rand() * 6);
  for (let i = 0; i < ops; i += 1) {
    const element = ELEMENTS[Math.floor(rand() * ELEMENTS.length)];
    const ts = Math.floor(rand() * 5);
    const actor = ACTORS[Math.floor(rand() * ACTORS.length)];
    if (rand() < 0.5) replica.add(element, s(ts, actor));
    else replica.remove(element, s(ts, actor));
  }
  return replica;
}

// Commutativity: merge order must not matter.
for (let seed = 1; seed <= 40; seed += 1) {
  const rand = mulberry32(seed);
  const a = buildReplica(rand);
  const b = buildReplica(rand);
  assert.deepEqual(a.merge(b).values(), b.merge(a).values(), `commutative failed at seed ${seed}`);
}

// Idempotence: merging a replica with itself changes nothing.
for (let seed = 1; seed <= 40; seed += 1) {
  const a = buildReplica(mulberry32(seed));
  assert.deepEqual(a.merge(a).values(), a.values(), `idempotent failed at seed ${seed}`);
}

// Associativity: grouping must not matter.
for (let seed = 1; seed <= 40; seed += 1) {
  const rand = mulberry32(seed);
  const a = buildReplica(rand);
  const b = buildReplica(rand);
  const c = buildReplica(rand);
  assert.deepEqual(
    a.merge(b).merge(c).values(),
    a.merge(b.merge(c)).values(),
    `associative failed at seed ${seed}`,
  );
}

// Permutation convergence: folding three replicas in every order agrees.
function permutations(items) {
  if (items.length <= 1) return [items];
  const out = [];
  for (let i = 0; i < items.length; i += 1) {
    const rest = items.slice(0, i).concat(items.slice(i + 1));
    for (const tail of permutations(rest)) out.push([items[i], ...tail]);
  }
  return out;
}

for (let seed = 1; seed <= 25; seed += 1) {
  const rand = mulberry32(seed);
  const replicas = [buildReplica(rand), buildReplica(rand), buildReplica(rand)];
  const results = permutations(replicas).map((order) =>
    order.slice(1).reduce((acc, r) => acc.merge(r), order[0]).values());
  for (const result of results) {
    assert.deepEqual(result, results[0], `permutation convergence failed at seed ${seed}`);
  }
}
console.log('ok - merge is commutative, idempotent and associative on generated replicas');
