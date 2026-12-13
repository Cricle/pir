# pir-builtins

The aggregate catalog of [`pir`](https://crates.io/crates/pir-sdk)'s builtin
plugins: registration order, default-enable and replaceable flags, and the
host-feature mapping.

This crate owns one table and no implementations. Each builtin's pure logic
lives in its own `pir-builtin-*` crate; this one lists them in the historical
order (`subagent, mode, foreman, plan, mcp, codemode, context-mode,
tool-search, tool-repair, todo, memory, phone`) and records which are enabled
by default. `subagent`, `mode`, `foreman`, `plan` and `todo` are on; the rest
are off — `phone`, for example, binds a local port and holds a server task.

It depends only on [`pir-plugin-api`](https://crates.io/crates/pir-plugin-api)
and the implementation crates, never on `pir-core` or `pir-sdk`, so the engine
consumes the catalog without any dependency edge back into it.

## One table, two projections

- `KNOWN_BUILTINS` is feature-independent: every builtin this workspace knows
  about, with its order, default-enable flag, replaceable flag and the host
  cargo feature that compiles it in. A host reads it to explain a *missing*
  builtin ("not compiled into this build: the `mcp` feature is off"), which by
  definition needs rows this build does not have. `pir-core` also reads it for
  the factory table's flags through `known_or_panic`, so this is the single
  metadata owner.
- `descriptors` is the same table projected onto the builtins this build
  actually compiled.

## License

MIT OR Apache-2.0.
