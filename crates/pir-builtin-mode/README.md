# pir-builtin-mode

Host-neutral mode domain: the `ModeId` label and phases, approval records,
journal replay, delegation routing, the plan of record, and the band/panel text.

This crate holds **no engine and no host**: it is the logic half of the mode
builtins, split out so it can be tested on its own and reused by a host that is
not the pir coding agent. The host half (tool registration, JS bindings,
session wiring) lives in `pir-core`; this crate never depends on it, nor on
`pir-sdk`.

It also owns no *policy* about which modes exist. `ModeId` is an open label
(`normal` is the only reserved one), and the two shipped allowlists
(`FOREMAN_ALLOWED_TOOLS`, `PLAN_ALLOWED_TOOLS`) are data a plugin passes to its
`ModeDefinition` in `pir-core`. That is what lets a third party add a mode
without changing this crate.

## What is here

| Item | Kind |
|---|---|
| `ModeId` label, phases and their transitions | pure, host-free |
| approvals | pure, host-free |
| journal replay | pure, host-free |
| delegation routing | pure, host-free |
| `<session>.plan.json` (`PlanFile`/`PlanTask`: plan text, acceptance commands, ordered steps) | file I/O, no engine |
| band/panel text rendering, including the plan section | pure, width-clipped |

Pure means these functions are deterministic and side-effect free: given the
same input they return the same output, and nothing here opens a socket, reads
the process environment or touches a session. `plan_file.rs` is the one module
that touches the filesystem, and only at the path it is handed.

## Using it

The engine consumes this crate through
[`pir-builtins`](https://crates.io/crates/pir-builtins), the aggregate
catalog that owns builtin order and default-enable flags. A host that wants
only these types can depend on it directly:

```toml
[dependencies]
pir-builtin-mode = "0.3"
```

## License

MIT OR Apache-2.0.
