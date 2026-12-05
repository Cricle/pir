`src/lwwset.js` is a partial implementation of a Last-Write-Wins Element Set
(LWW-Element-Set), a convergent CRDT for two replicas. `README.md` is the
complete contract and the source of truth.

The visible suite (`node --test`) is green, but it only covers the easy paths;
several guarantees in `README.md` are not met. Implement the README exactly:

```bash
node --test
```

Pay particular attention to the parts a happy-path implementation gets wrong:
the stamp total order (equal `ts` must be broken by `actor`), the add-wins
presence rule for equal stamps, deterministic `values()` order, a pure
non-mutating `merge`, the merge laws (commutative / idempotent / associative),
`toJSON`/`fromJSON` round-trip stability, and validation errors that leave the
replica unchanged.

Keep it CommonJS and dependency-free, and keep the exports `LwwSet` and
`LwwError`.
