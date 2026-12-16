# pir-js-runtime

An embedded QuickJS + Node-compatible JavaScript runtime, usable **without**
`pir`. It owns the whole stack a script needs:

- **Node builtins**, in pure Rust over `serde_json::Value`: `fs`, `path`,
  `crypto`, `child_process`, `sqlite`, `http`, `zlib`, `worker_threads`, …
  (`pir_js_runtime::pir_node`). Host state arrives through the
  `NodeContext` / `NodeHooks` traits, with `NullContext` / `NullHooks`
  defaults for a bare embedder.
- **The embedded JS layer**: the Node module shims, the CJS runtime, the
  `Buffer` / `process` / `fetch` globals, all compiled into the binary
  (no files to ship next to it).
- **The module loader**: CommonJS + ESM, `node_modules` resolution, a
  TypeScript strip (SWC), and ESM→CJS for `require(esm)`.
- **The QuickJS host**: the async engine, the C-ABI value bridge, hook
  dispatch and the JS-visible `process`/stdio routing.

`pir` depends on this crate and re-exports it, so pi's extension runtime and
`pir js` are the same engine an embedder gets.

## Run a script

```rust,no_run
use pir_js_runtime::script::{resolve_script_path, run_script};

# async fn demo() -> i32 {
let path = resolve_script_path("hello.js").expect("entry file");
run_script(path, vec!["--flag".into()], "my-cli".into(), Vec::new()).await
# }
```

`run_script` builds a script-mode runtime (real stdio, real argv, real fs
roots, `process.exit`), runs the entry module, drains the event loop and
returns the exit code. `run_eval` is the `-e` / stdin form.

The crate ships exactly that as a runnable example:

```bash
cargo run -p pir-js-runtime --example node_like -- hello.js
cargo run -p pir-js-runtime --example node_like -- -e 'console.log(require("fs").readdirSync("."))'
```

## Features

- `js-engine` *(default)* — the loader/transpiler stack, the embedded shims
  and the QuickJS host. Without it the crate is the pure `pir_node` builtin
  surface plus the engine-free data types. It enables `sqlite` and `zstd`.
- `sqlite` — `node:sqlite` / better-sqlite3 over the bundled SQLite
  amalgamation. This is the only C build the Node surface needs; an embedder
  that does not use it can leave it off.
- `zstd` — `node:zlib`'s `zstdCompress` / `zstdDecompress` (the `zstd-sys` C
  build). Also optional for the same reason.
- `js-jit` — the Cranelift tiered backend, attached per runtime at run time
  (`PIR_EXT_JIT=1`). Deliberately not in `default`: it is a measured win on
  arithmetic loops and a slight loss on the call-dense shape extension modules
  have.

## Host seams

The runtime must work without a front end, so the few answers only a host
knows go through traits with null defaults: `SystemPromptRenderer`,
`ModelsJsonErrorProvider`, `HostFnExtension` and a global-limits source. With
nothing installed the JS side sees the prelude's fallbacks; `pir` installs real
implementations before it builds its first runtime.

## Environment

`PIR_EXT_SHIM_SRC` (load shims from source instead of the embedded blobs),
`PIR_EXT_BYTECODE` (compile instead of using the cached bytecode),
`PIR_EXT_JIT` (select the JIT policy), `PIR_QJS_ALLOC` (allocator seam),
`PIR_JS_MEMORY_MB` (heap cap for a script run), `PIR_AGENT_DIR` /
`PIR_CODING_AGENT_DIR` / `PI_CODING_AGENT_DIR` (agent dir, for the npm root and
the bytecode cache).

## License

MIT OR Apache-2.0.