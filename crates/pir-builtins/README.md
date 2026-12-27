# pir-builtins

The aggregate catalog of [`pir`](https://crates.io/crates/pir-sdk)'s builtin
plugins: registration order, default-enable and replaceable flags, and the
host-feature mapping.

This crate owns one table and no implementations. Each builtin's pure logic
lives in its own `pir-builtin-*` crate; this one lists them in the historical
order (`subagent, mode, foreman, plan, mcp, codemode, context-mode,
tool-search, tool-repair, todo, memory, phone`) and records which are enabled
by default — none are: every builtin loads only when named (`-e
builtin:<name>`, `settings.extensions`, or `--tools`).

It depends only on [`pir-plugin-api`](https://crates.io/crates/pir-plugin-api)
— never on `pir-core`, `pir-sdk`, or the implementation crates — so the engine
consumes the table without any dependency edge back into it.

## The table

`KNOWN_BUILTINS` is feature-independent: every builtin this workspace knows
about, with its order, default-enable flag, replaceable flag and the host
cargo feature that compiles it in. A host reads it to explain a *missing*
builtin ("not compiled into this build: the `mcp` feature is off"), which by
definition needs rows this build does not have. `pir-core` reads it for its
factory table's flags through `known_or_panic`, so this is the single metadata
owner. The concrete `AgentPlugin` factories live in `pir-core`.

## License

MIT OR Apache-2.0.
