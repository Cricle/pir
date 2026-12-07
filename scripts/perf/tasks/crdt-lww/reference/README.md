# lwwset — a Last-Write-Wins Element Set (LWW-Element-Set CRDT)

A dependency-free, offline CRDT between two replicas must converge to the exact
same state **no matter what order the updates arrive in**. This document is the
complete contract and the source of truth. Every rule below is normative.

## Exports

```js
const { LwwSet } = require('./src/lwwset.js');
```

`LwwSet` is a class.

## Model

A replica holds two independent *tombstone registers* for every element:

```text
adds:    Map<element, stamp>      // latest add
removes: Map<element, stamp>      // latest remove
```

where `element` is a non-empty string and `stamp` is an **orderable value**:

```text
stamp = { ts: <finite number>, actor: <non-empty string> }
```

`ts` is a logical clock (not a wall clock) and `actor` is the replica id.

### Stamp ordering — total, deterministic, no ties

Stamps are compared **lexicographically**:

1. higher `ts` wins;
2. if `ts` is equal, the **lexicographically greater `actor`** wins;
3. if both are equal the stamps are identical.

`ts` must be a finite number; `actor` must be a non-empty string. Anything else
is an `LwwError` (`INVALID_STAMP`).

> Two different stamps are never equal under this order. That is what makes the
> merge order-independent; there is no "keep the first one seen" rule anywhere.

### Presence

An element is **present** iff both hold:

```text
adds has element                       AND
(removes lacks element  OR  adds[element] >= removes[element])
```

So a remove only wins if its stamp is **strictly greater** than the add's
stamp. A remove whose stamp is less than or equal to the add's stamp does not
hide the element; this is the "add-wins" tie rule. (Equivalently: the element
is absent only when `removes` holds a stamp strictly greater than
`adds`.)

## `new LwwSet()`

Starts empty.

## `add(element, stamp)` / `remove(element, stamp)`

Record a tombstone. A call is **accepted** iff `stamp` is greater than the
tombstone currently held for that element in that register (or the register is
empty). Otherwise the call is a **no-op** (an older update must not undo a newer
one).

Both methods return `true` when accepted and `false` when they were a no-op.
An accepted call mutates the replica.

Validate the arguments **before** touching any state: a bad element or stamp
throws `LwwError`, and a throw must leave the replica **unchanged**.

## `has(element)` → boolean

Presence per the rule above. `has` of an element that was never added is `false`.

Like `add`/`remove`, validate the argument first: a non-string or empty element
throws `LwwError` with `INVALID_ELEMENT`. Do not return `false` for an invalid
element — that would make a caller mistake a malformed argument for absence.

## `values()` → string[]

Every present element, **sorted ascending by JavaScript default string order**
(`Array.prototype.sort()` with no comparator). Deterministic order is part of
the contract: two converged replicas must return byte-identical arrays.

## `merge(other)` → LwwSet

Returns a **new** `LwwSet` holding the union of both replicas:

```text
for every element in adds ∪ removes of either side:
  merged.adds[element]    = max(a.adds[element],    b.adds[element])     // stamp max, ignore missing
  merged.removes[element] = max(a.removes[element], b.removes[element])
```

`merge` must not mutate `this` or `other`.

The result must satisfy, for all replicas `a`, `b`, `c`:

```text
a.merge(b).values()  deepEqual  b.merge(a).values()          // commutative
a.merge(a).values()  deepEqual  a.values()                   // idempotent
a.merge(b).merge(c).values() deepEqual a.merge(b.merge(c)).values()  // associative
```

Folding any sequence of replicas in any permutation must produce identical
`values()`. The hidden tests check this on generated data, so a "merge keeps
whichever side it iterates first" implementation fails.

## `toJSON()` → plain object / `LwwSet.fromJSON(obj)` → LwwSet

```js
// toJSON() shape — exactly these keys, extras are not allowed
{
  adds:    { "<element>": { "ts": 5, "actor": "a" }, ... },
  removes: { "<element>": { "ts": 3, "actor": "b" }, ... }
}
```

`fromJSON` must reject (`LwwError`) an object that is not an object, whose
`adds`/`removes` are not objects, or that carries a malformed stamp. It must
**not** require the keys to be sorted.

`toJSON` must be **stable**: serializing a replica twice gives deep-equal
objects, and `LwwSet.fromJSON(x.toJSON()).toJSON()` is deep-equal to
`x.toJSON()`. A round trip must preserve `values()` exactly.

## `LwwError`

`class LwwError extends Error` with `.code` set to one of:

```text
INVALID_STAMP    // malformed stamp (see Stamp ordering)
INVALID_ELEMENT  // element is not a non-empty string
INVALID_STATE    // fromJSON received a structurally invalid object
INVALID_ARGUMENT // argument count/type wrong for a method
```

Construct with `new LwwError(code, message)`; `.message` is the given message
and `.name` is `'LwwError'`.

## Worked example

```js
const a = new LwwSet();
a.add('x', { ts: 1, actor: 'a' });          // true
a.remove('x', { ts: 1, actor: 'b' });        // true  (remove stamp > add stamp? no: equal ts, actor b > a, so remove stamp is GREATER)
a.has('x');                                  // false — remove stamp > add stamp
a.values();                                  // []

const b = new LwwSet();
b.add('x', { ts: 5, actor: 'a' });           // true
const merged = a.merge(b);
merged.has('x');                             // true — add ts 5 beats remove ts 1
merged.values();                             // ['x']
a.has('x');                                  // false — merge did not mutate a
```

## Dependency rules

- CommonJS, Node standard library only, no `npm install`, no network.
- Keep the export name `LwwSet` (and `LwwError`) exactly as documented.
- Do not add a `package.json` dependency section beyond `name`/`version`/`main`.
