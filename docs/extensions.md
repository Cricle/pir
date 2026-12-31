# Extensions

Extensions are JS/TS modules that add tools, slash commands, UI, providers, and
event handlers. pir runs them on an embedded QuickJS runtime with SWC
transpilation — no Node, no npm at runtime — and implements the Node surface
they use (`node:fs`, `node:path`, `child_process`, `zlib`, `http`, `sqlite`, …)
in Rust.

### JIT status

The engine is the `quickjs-jit` distribution, which carries the versioned JIT
ABI but runs its QuickJS-NG interpreter by default. A compiling backend exists
and works: the `js-jit` cargo feature builds it in, and `PIR_EXT_JIT=1` enables
it for a process. Both are off in a default build.

**The comparison that matters for a migrating user is Node**, since upstream pi
runs extensions on Node/V8. Measured on this host by installing a real plugin
(`pi-tool-repair` 0.3.10, via `pir install`) and driving one scripted turn
against a mock provider (warm, 3-rep median; peak RSS sampled from the child's
`PeakWorkingSetSize`):

| engine | peak RSS | startup → first output | 2-turn settle |
|---|---|---|---|
| Node (pi, V8 + jiti) | 133.2 MB | 933 ms | 1198 ms |
| **pir (QuickJS interpreter)** | **86.0 MB** | **257 ms** | **414 ms** |
| pir (QuickJS + JIT) | 90.9 MB | 288 ms | 472 ms |

pir is about 35% lighter and roughly 3× faster to start and to run a turn than
Node on the same plugin, because it never pays V8's heap or jiti's compile. The
JIT adds only ~5 MB of code cache — but on extension code it is a small net
*loss* on time, which is why it stays opt-in.

Within QuickJS, what JIT costs and earns (same host, one compile worker, against
the same crate as a plain interpreter):

| workload | interpreter | JIT | |
|---|---|---|---|
| pure arithmetic loop | 12.5 ms | 10.0 ms | 1.24x |
| very long single loop | 12.0 ms | 4.9 ms | **2.44x** |
| extension-style driver calling short helpers | 97.6 ms | 100.7 ms | ~1.0x |

The split is the point. A native call from compiled code goes through the
generic CALL bridge — about ten interpreter calls of bookkeeping — and a loop
only amortizes that across *unboxed* work. Extension modules are the other
shape: wrapper loops that call short helpers every iteration, so the fork
refuses to compile any function that contains a JS call, and the default stays on
the interpreter.

What the fork fixed, each verified rather than assumed (see the patch comment in
the workspace `Cargo.toml`):

- **Teardown could abort the process.** A panic while the runtime lock was held
  poisoned it, and the guard's `Drop` re-unwrapped that poison inside a
  destructor — non-unwinding, so the process aborted (`jit` exit 101 where the
  interpreter exits 0). The lock is now poison-tolerant and the detach is
  non-blocking.
- **A compiler panic burned the retry budget.** A Cranelift panic is a backend
  bug, identical on every attempt; the function is now blacklisted on the first
  one instead of after four.
- **`BaselineOnly` compiled functions that lose.** Two holes: a function with no
  loop or no call was compiled though it cannot repay the native call bridge
  (captured arrows 0.15x, wrappers 0.66x), and a function whose *body* is shorter
  than its entry bookkeeping stayed compiled because the entry-dominated check
  lived only in the Tier 2 scan this policy never runs (a helper called as
  `leaf(3)` measured 0.60x). The first is now refused before the queue; the
  second is demoted back to the interpreter once its measured per-entry time
  proves the overhead dominates — the same `ENTRY_DOMINATED_BASELINE_NS` rule
  upstream has, wired onto the `BaselineOnly` maintenance path.

The attach itself is new: upstream's `Jit::attach` takes the synchronous
`Runtime`, and no public API reached the one an `AsyncRuntime` owns, so a host
like this one could never attach a backend at all. `AsyncRuntime::attach_jit_backend`
is part of the core fork.

An extension author needs to do nothing: extensions run on the interpreter by
default, and the shipped binary does not enable `js-jit`.

### Ahead-of-time boundary

Two different things are called "AOT" and only one transfers to a plugin host:

- **Compiling plugin source to native code** does not. Perry (`PerryTS/perry`)
  is the closest real implementation — SWC → LLVM, no runtime or JIT in the
  output binary, hello world ~300 KB — but its plugin model is a different
  ecosystem, not a faster pi. Perry plugins are Perry-compiled
  `.dylib`/`.so` files exporting `plugin_activate(api_handle)`; the host must
  be a Perry program (plugin dylibs leave `perry-runtime` symbols unresolved:
  "One GC, one arena, one runtime"). pi plugins are npm TS modules calling
  `pi.on`/`pi.registerTool` on a JS object. Bridging would mean rebuilding the
  pi ExtensionAPI as a Perry library and recompiling every plugin, which is the
  opposite of "zero changes to pi plugins". The language layer blocks most real
  plugins before that: Perry documents no `eval()`, no dynamic
  `require()`/`import()`, and `pi-tool-repair` depends on TypeBox, whose
  compiler builds validators with `globalThis.Function(...)` at run time. Perry's
  own answer to that is `--enable-js-runtime`, which links QuickJS back in and
  is documented as "on par with adding a JIT to the binary" — i.e. the runtime
  compiler cannot leave the process if arbitrary code can arrive at run time.
  Compiling on the user's machine instead needs a 178 MB compiler package plus
  LLVM/linker (~1.5 GB on Windows), which breaks plugin-install-friction. One
  of the three constraints (no compiler in-process / zero plugin changes /
  frictionless install) has to give, and Perry does not change that.
- **Compiling JS to QuickJS bytecode out of band** does. That is what the
  extension runtime already does, and install now moves it to the right moment:
  `pir install` / `pir update` compile a package's extension modules and their
  relative imports into the bytecode cache, so the first session after an
  install loads bytecode instead of paying SWC + engine compile. The pass
  compiles only (`Module::declare` never runs plugin code), is bounded, and can
  never fail an install; `PIR_EXT_WARM=0` disables it.

Measured, in-place (no dir copies, which on Windows adds a first-read cost to
whichever side is measured second), `--help-extensions` over 40 modules:

| module size | cache on (load blob) | cache off (compile) | effect |
|---|---:|---:|---|
| ~0.5 KiB | 121 ms | 127 ms | none — below the 1 KiB cutoff |
| 32 KiB | 109 ms | 194 ms | 1.8x faster |

A blob carries the module record plus its debug table and is ~2x the source, so
below 1 KiB the extra read costs more than the compile it replaces. Sources
under `MIN_CACHE_SOURCE_BYTES` are therefore never cached; real plugins (12–81
KB blobs for `pi-tool-repair`) sit well above it.

Load an extension with `-e <path>` (file or directory). Discovery also reads:

- `<agentDir>/extensions`
- `<cwd>/.pi/extensions` (trust-gated)
- installed packages (see [`customization.md`](customization.md#packages))

`--no-extensions` disables all discovery; an explicit `-e` path still loads.
`--only-builtin` is the fast path between default discovery and
`--no-extensions`: it loads only Rust builtins (plus explicitly named
`builtin:<name>` entries), with no QuickJS runtime at all.

## Runtime internals

The sections above describe the contract an extension author sees. This one
describes the machinery behind it, for people debugging a slow start, a stuck
handler, a refused import or a memory cap. The code is split across
`crates/pir-js-runtime/` (engine, Node surface, shims, bytecode cache, module
resolution) and `crates/pir-core/src/extensions/` (the host adapter: actor
mailbox, host functions that reach the agent, limits wiring); `pir-core`
re-exports the runtime's types so `crate::extensions::…` keeps resolving.

### Native value bridge

Two bridges cross the Rust↔JS boundary, and the hot one no longer encodes
JSON. `globalThis.__pir_native` exposes functions that take and return live
QuickJS values (`Object`/`Array`/primitive) and convert them to and from
`serde_json::Value` trees in-process (`runtime/native_bridge.rs`). The context
snapshot, event dispatch, tool execution and the models/usage/tool/command
snapshots cross as objects — no `JSON.stringify`/`JSON.parse` at the seam. The
older `__pir_host` string table remains as the fallback: prelude call sites
guard with `typeof __pir_native?.x === "function"`, so a boot path without the
native tier degrades to the string bridge unchanged. Extension source files are
not modified by any of this.

The recursive JS→JSON walk is capped at 4096 levels: a pathologically nested
value throws a JS error instead of overflowing the native stack. Setting an
own key called `__proto__` goes through `Object.defineProperty`, because the
ordinary `[[Set]]` path would either drop the value or re-point the prototype.

### Node builtins in Rust

The Node/npm surface an extension sees (`node:fs`, `node:crypto`,
`child_process`, `zlib`, `http`/`net`, `worker_threads`, `node:sqlite`,
`bcrypt`, `dns`, `path`, `os`, `process`, …) is implemented in Rust in
`crates/pir-js-runtime/src/pir_node/`, over `serde_json::Value` and one
`NodeError` shape (`{ok:false, code, message, syscall, path, errno}`, with
Node's libuv `errno`). It does not depend on rquickjs; the single entry point
`NodeRuntime::invoke(module, op, &Value)` dispatches `os`, `process`, `path`,
`crypto`, `zlib`, `sqlite`, `bcrypt`, `child`, `fs_watch`, `fs`, `dns`, `npm`,
`http`, `worker`. The JS side reaches it through one funnel,
`globalThis.__pirNode.invoke(module, op, payload)`, which passes live values;
the legacy `__pir_host.node`/`nodeExt` string entries stay as a wire-only
transport that parses the JSON once and calls the same `NodeRuntime`, so the
two transports cannot diverge.

Byte-heavy calls skip the generic funnel: `__pirBufferCodec`, `__pirPath`, and
the `__pirFsRead`/`__pirFsWrite`/`__pirCryptoDigest`/`__pirCryptoHmac`/
`__pirCryptoRandom` kernels take live `Uint8Array`/string arguments and return
live values, so a multi-MB read, write or digest never base64-encodes its
payload on either leg. Every call site keeps the `__pirNode.invoke` or pure-JS
branch as fallback; a host kernel failure after the shape was accepted is
rethrown with the same `code`/`syscall`/`path`/`errno` shape instead of falling
back, so a partially written append is never replayed. Metadata-shaped calls
skip the funnel too: `__pirFsStat`, `__pirFsExists`, `__pirFsReaddir` and
`__pirProcessCwd` answer the exact Node shape (and `process.cwd()` is memoized
in the shim and cleared by `process.chdir`, whose host op updates the
runtime-local cwd rather than the host process's). The same shape rules apply
to `__pirUrlParse` and `__pirInspect`: a call whose argument shape they do not
own answers `undefined` and the shim runs its own Node-exact implementation.

`tests/perf_parity.rs` runs a 51-operation corpus through `pir js` and a real
`node` and prints ns/op plus the share within 1x/2x/4x/10x (`#[ignore]`d
because it needs Node on `PATH`; `PIR_PERF_THRESHOLD=0.8` enforces the target).
The remaining gap is structural: `EventEmitter#emit`, `new URL`,
`JSON.stringify`, `querystring.parse` and `path.join` are sub-microsecond
builtins V8 inlines into the caller, while the embedded engine pays an
interpreter dispatch plus a C-ABI crossing.

### AOT shim bytecode

The embedded JS shims are compiled to QuickJS module bytecode offline, so a
runtime does not parse ~4 MB of shim source at boot. `cargo run --bin
pir-gen-bytecode --features extensions` writes
`crates/pir-js-runtime/assets/bytecode/`:

- `prelude.js.txt.qc` — the script-boot shim evaluated per runtime
  (`eval_shim_precompiled`);
- `node_globals.js.txt.qc` and `node_modules_bootstrap.js.txt.qc` — the two
  Node-compat boot bundles, compiled under synthetic names because their text
  is assembled from many file-backed shims;
- `v/*.qc` — every virtual module the loader can resolve, compiled under its
  **canonical** name. QuickJS keys its module cache by the resolved name, so
  the name inside the bytecode must match what the resolver returns; otherwise
  every import would create a fresh module instance.

Each blob is a 52-byte guard header —
`magic("PIRQCJS\0", 8) | format_version=1 (u32 LE) | payload_len (u32 LE) |
flags=0 (u32 LE) | sha256(payload) (32)` — followed by engine bytecode.
`api::bytecode::payload` checks the magic, format version and length, and the
manifests `manifest.txt`/`virtual-manifest.txt` pin the payload digests (checked
with a `Module::load` smoke test for every blob). A stale or upgraded-engine
blob falls back to the deflated-source path instead of loading. Bytecode is
bound to the build's QuickJS version and endianness: regenerate after editing
a shim, changing the shim registry, or upgrading the engine. The raw shim
sources live in `crates/pir-js-runtime/assets/js/*.js.txt` and are embedded
deflate-compressed (`scripts/gen_shims_deflate.py`, `--check` to verify) — the
blobs must stay outside `src/` because the source-hygiene gate reads every
file under `src/` as UTF-8 text.

`PIR_EXT_BYTECODE=0` forces the source path; because the guard records the
payload and not the source, editing a `.js.txt` without regenerating would
otherwise silently keep running the old blob. `PIR_EXT_SHIM_SRC=1` reads a
shim's source from the checkout's `assets/js/` instead of the embedded blob
(dev only: an installed or moved binary keeps the blob; a missing file falls
back to it too). The edit loop for a shim is `PIR_EXT_SHIM_SRC=1
PIR_EXT_BYTECODE=0`.

### Disk extension bytecode cache

On-disk extension modules still have to be transpiled by SWC and compiled by
QuickJS the first time a source revision is seen. `bytecode_cache` persists
that compiled module and reloads it with `Module::load`, so the work happens
once per source revision instead of once per start, worker runtime or reload:

- The key is `sha256("pir-ext-bytecode-3" NUL module name NUL raw source
  bytes)`, taken **before** SWC, so a hit skips both transpile and compile; an
  edited file always misses. Bump `CACHE_SCHEMA` when transpiler output for
  unchanged input changes; QuickJS encodes its own bytecode version, so an
  engine upgrade fails `Module::load` and falls back rather than misreading an
  old blob.
- Files live at `<agent_dir>/cache/ext-bytecode/<key>.qc`; writes are
  temp-file + rename so concurrent `pir` processes never read a partial blob.
  The directory is pruned once per process and then every 64 writes to at most
  1024 files / 64 MiB, oldest first, down to 768 files / 48 MiB. The
  in-process cache is capped at 512 entries / 32 MiB and reads blobs up to
  16 MiB.
- Failure is always soft: a blob `Module::load` rejects is evicted and the
  caller falls back to `Module::declare`; a read-only directory just means "no
  cache". Blobs keep debug info (`strip_debug: false`) — without it QuickJS
  rejects dynamic `import()` from a cached module.
- Sources below `MIN_CACHE_SOURCE_BYTES` (1024) are never cached: a blob is
  ~2x its source, so the extra file read costs more than recompiling a tiny
  module.
- `PIR_EXT_BYTECODE_CACHE=0` (also `false`/`off`) disables reads and writes;
  deleting the directory is always safe.
- The install-time warm pass (`warm.rs`, `PIR_EXT_WARM=0` to disable) compiles
  a package's ESM modules and their relative imports into the cache ahead of
  the first start: it compiles only (`Module::declare` never runs plugin code),
  caps a pass at 512 files / 32 MiB of raw source, and never fails an install.
  CJS/JSON interop wrappers keep the source path (they are tiny and only
  reference the real module).

### Module resolution and sandbox roots

On-disk modules are authority-checked before they are read:

- **Canonical containment.** Every resolved file is canonicalized and must
  `starts_with` a registered canonical root, so symlinks and `..` are judged
  by the real target, never the spelling.
- **Entry gating.** `-e <dir>` registers that directory; `-e <file>` registers
  its package entry root. Each discovered entry is re-checked before its source
  is read and fails with `entry is outside the allowed extension roots or not a
  real file` when it is outside.
- **Relative, absolute and `file:` imports.** Relative imports resolve against
  the importer's real directory and must stay under a root; `file:` URLs and
  absolute paths are accepted, a non-local file URL or a path outside every
  root is rejected with `outside the allowed extension roots`.
- **Bare-package scope.** Bare ESM imports and `require` resolve through
  `node_modules`/`package.json`; the resolved file must be under its package
  root, and the package root is auto-registered only for a real installed
  package (a `#`-alias or an externally linked tree cannot grant a new root).
  Unknown `node:` builtins and native `.node` addons stay rejected.
- **Identity.** A module's canonical path is encoded into a synthetic
  `pir-ext:` name (`%`, `?` and `#` escaped); a `?query`/`#fragment` suffix
  remains part of the id, so `./x.mjs` and `./x.mjs?v=1` are distinct modules
  as in Node. Loading an id re-canonicalizes the path and refuses it if the
  real file no longer matches that id.

### Timing the extension startup

`PI_TIMING=1` logs one `pir-timing: <phase>: <ms>ms` line per phase to stderr;
no prompts, payloads or credentials ever reach the log. Phases include
`ext.runtime.start` (actor + QuickJS + prelude), `ext.runtime.plan_only` (a
plan-only handle for `--only-builtin`), `ext.runtime.load` (discovery + SWC +
module evaluation), `plugins.host.build`, first `ext.event.<name>` dispatch,
`ext.handler.<event>` (one handler invocation, with a sanitized identity and
ok/error), `ext.host.<module>.<op>` (a blocking bridge call over 50 ms),
`ext.background_job`, `loadout.first_build`, `prompt.system_prompt_build`,
`provider.first_request_send` and `provider.first_stream_event`. Each phase
label is emitted at most once per process (except per-handler/host/background
lines, which repeat per occurrence); a `--only-builtin` run logs
`ext.runtime.plan_only`, never `.start`/`.load`. With `PI_TIMING=1` a load also
logs the resolved limits (`pir-ext: resolved limits: memory=… stack=… …`).

### Event-dispatch budgets and actor responsiveness

All extensions share one QuickJS actor thread, and four rules keep a stuck
handler from holding the host:

1. **Command budget.** `callTimeoutMs` is enforced both on the caller's
   runtime and on the actor: the tokio wait and the QuickJS interrupt deadline
   expire together, and the actor aborts JS execution.
2. **Background preemption.** A promise continuation left by a finished
   command (no command in flight) runs under the per-call budget and is
   interrupted 100 ms after a host command is queued, so a prompt/tool/UI
   action never waits behind background work; the runtime is recovered before
   that command runs.
3. **`before_agent_start` budget.** The shorter `beforeAgentStartTimeoutMs`
   (default 10 s) applies; on expiry the run proceeds with a warning, the
   reply is discarded, and side effects queued after the timeout are dropped
   by dispatch epoch.
4. **Manifest discovery cache.** `ManifestCache` keeps up to 128 parsed
   `package.json` values, validated against the live file's length+mtime; a
   changed manifest is re-read and `/reload` clears the cache.

The same QuickJS interrupt handler also consults an external abort flag
installed for worker runtimes, so a parent `terminate`/`/reload` stops a pure
synchronous loop (`while (true) {}`) at the next bytecode boundary. The
remaining limit: a host bridge call that blocks longer than the budget (a huge
`readdir`/`readFile`, an uninterruptible OS call) cannot be interrupted by
QuickJS — the caller's deadline returns but the actor stays in the call. Raise
`extensionLimits.callTimeoutMs`/`beforeAgentStartTimeoutMs` for legitimate
handlers.

### When the heap cap trips

The over-allocating call fails with a clear error, and the session and every
other extension stay usable (the pending exception is cleared, the job queue
drained, GC run):

```
tool `memoryHog` failed: extension exceeded its JS memory limit (512 MB);
raise `extensionLimits.memoryMb` in ~/.pi/agent/settings.json or set
PI_EXT_MEMORY_MB (0 = no limit)
```

Approaching the cap (≥ 80%) logs one warning per crossing:

```
pir-ext: JS heap at 430 MB of the 512 MB memory limit (83%); raise `extensionLimits.memoryMb` ...
```

The QuickJS allocator is the system allocator by default; `PIR_QJS_ALLOC=pool`
selects a size-class pool (64 KiB slabs, small blocks from per-class free
lists, larger blocks forwarded to the system allocator). Each runtime,
including every worker runtime, owns its own pool. With the pool selected,
`PIR_QJS_ALLOC_STATS=1` prints one
`PIR_QJS_ALLOC stats allocs=… alloc_bytes=… frees=… large=… in_use_bytes=…`
line when that runtime is torn down. Limits resolve in this order: an
explicitly injected `ExtensionLimits` (SDK/embedders) wins verbatim, then
`PI_EXT_*`, then global settings, then defaults; `/reload` re-applies them.
`PI_EXT_STACK_MB` above 16 clamps to 16 — rquickjs reads any request above its
`MAX_SANE` (16 MiB) as `0`, which would silently disable QuickJS's stack
check instead of reporting an error, so the actor reserves twice the JS stack
plus 8 MiB of native headroom.

### Queue bounds

Every host↔JS queue is bounded and the bound is visible. Where the source can
pause, the producer waits (real backpressure: the OS pipe/socket stops being
read); only where Node coalesces or truncates (watcher notifications, blocking
`spawnSync`) does the queue drop, and every drop is counted via `ext_diag!`
(repeat-collapsed by the logging router). The provider event stream
(`pir-ai-types`) uses the same pattern (capacity 32 + producer backpressure).

| Queue | Bound | When full | Observation |
|---|---|---|---|
| `fs.watch` events | 1024 events per watcher | drop oldest, keep delivering | `dropped` count in every poll + `ext_diag!` on first drop and every 1024 |
| `fs.watch` watchers | 64 live per process | new `fs.watch` fails | — |
| `child_process` async `spawn` output | 8 MiB per stream | reader parks; pipe fills, child blocks on write; no byte dropped | `ext_diag!` on first park and every 4096 waits |
| `child_process.spawnSync` output | 8 MiB per stream | keep draining, drop oldest (`truncated: true`) | `truncated` field + `ext_diag!` |
| `worker_threads` mailboxes | 8 MiB message text per direction | drop newest data message; `error`/`exit` control records exempt | `droppedCount`/`dropped` in each receive envelope + `ext_diag!` |
| `worker_threads` registry | 64 workers (128 OS threads live across generations) | new worker fails | — |
| `fetch` response body | 8 MiB window | reader parks; TCP window closes until drained | `truncated` only for a defensive single-chunk overflow |
| `http.Server` pending requests | 256 parsed requests (64 connections, 1 MiB request-body window, 16 MiB body cap) | connection thread parks; closes after its 120 s deadline | `ext_diag!` on first park and every 256 waits |
| codemode sandbox events | 256 events per run | producer parks until `codemodePoll` drains; `idle` coalesced | drop + `ext_diag!` if a full queue never drains within 30 s |
| env-daemon output | 4 MiB unsent bulk; control lane unbounded by design | bulk parks the command reader | `ext_diag!` past 4096 frames / 4 MiB control |
| session client update buffer | 1024 `service_update` frames / 64 MiB | drop oldest | `pending_updates_dropped()` + `ext_diag!` |
| steering / follow-up inbox | unbounded by design, observed at 1024 messages | never dropped or blocked; drained every turn | `ext_diag!` past the water mark |
| `SessionEvent` bridge | 64 queued dispatches per session | drop newest; dispatch capped at 10 s | — |
| `message_update` | 16 per-delta wire strings ahead of the JS side (per-delta read-only dispatch) | the stream loop waits for the in-flight dispatch (backpressure, no drop); a failed dispatch is logged and skipped | `ext_diag!` |

### V8 diagnostics (`node:v8`)

The engine is QuickJS, so `node:v8` is a load-compatible diagnostic surface,
not V8 (`assets/js/v8_shim.js.txt`, `runtime/host_functions/v8_diagnostics.rs`):

- `getHeapStatistics()` samples the live QuickJS heap. `malloc_size` maps to
  both `total_heap_size` and `malloced_memory`, `memory_used_size` to
  `used_heap_size`, and `malloc_limit` to `heap_size_limit`; `total_available_size`
  is `max(0, malloc_limit - malloc_size)` when a cap is configured, otherwise
  `0`. The other fields (`total_heap_size_executable`, `total_physical_size`,
  `peak_malloced_memory`, `does_zap_garbage`, `number_of_native_contexts`,
  `number_of_detached_contexts`, `total_global_handles_size`,
  `used_global_handles_size`, `external_memory`) are documented zero
  placeholders, not measurements. The object carries exactly the fourteen keys
  Node v24 returns; `external_memory_high_water_mark` is not among them.
- `setFlagsFromString("--expose-gc")` only flips a per-runtime flag; `gc` is
  seeded into `vm` contexts created afterwards, the main global and existing
  contexts stay unchanged, and an explicit sandbox `gc` property wins. Other
  flags are inert.
- `GCProfiler.start()`/`.stop()`, `getHeapSnapshot`, `writeHeapSnapshot`,
  `Serializer`/`Deserializer` (and their defaults), `serialize`/`deserialize`,
  `queryObjects`, `isStringOneByteRepresentation`, `startCpuProfile` and
  `startupSnapshot.*` throw `ERR_NOT_SUPPORTED`. `getHeapSpaceStatistics()`
  returns `[]`, `getHeapCodeStatistics()` and `getCppHeapStatistics()` return
  zero-filled objects, `setHeapSnapshotNearHeapLimit` is a no-op, `promiseHooks`
  is an inert shape, and `stopCoverage`/`takeCoverage`/`stopCpuProfile` return
  `undefined`.
- `cachedDataVersionTag()` returns a stable non-zero FNV-1a tag seeded from
  the runtime identity (`pir/quickjs-ng`, platform, arch, Node baseline); every
  `setFlagsFromString()` call folds its argument in, so it changes when the
  flag set changes — the property callers use it for. It does not claim a V8
  code-cache version.

### Runtime notes

- `fs.watch` uses the native `notify` backend; fallback polling is adaptive —
  200 ms while changes are observed, backing off to 2 s after five quiet
  sweeps, reset by any change.
- Scripts run on a dedicated actor thread; Rust↔JS round-trips interleave
  without deadlock. A panic or `unload` invalidates captured `pi` handles.
- `/reload` re-executes extensions after removing old tools/renderers; each
  generation releases its child processes, worker threads, in-flight fetches,
  HTTP/TCP/Unix servers and sockets, `fs.watch` threads and file descriptors
  (at shutdown and from `Drop`), scoped so a reload cannot leak the discarded
  generation's resources.

## Trust boundary

An extension is not an OS sandbox. A loaded JS/TS extension can use the
Rust-backed `node:fs` surface, `child_process`, network-capable
modules, and `resources_discover`; those operations are not a substitute for
an allow-list or container boundary. Do not auto-load untrusted packages in a
process that has credentials or access to sensitive files. Use
`--no-extensions`/`--only-builtin` for untrusted prompts, and treat
`resources_discover` paths as extension-provided input rather than trusted
workspace paths. The runtime limits below bound selected allocations and call
budgets, but they do not revoke OS permissions or make blocking host syscalls
cancellable.

## Shape

```ts
export default function (pi) {
  pi.registerTool({
    name: "roll",
    description: "Roll a die",
    parameters: {
      type: "object",
      properties: { sides: { type: "number", description: "sides" } },
      required: ["sides"],
    },
    async execute(_id, params, signal, onUpdate, ctx) {
      const value = 1 + Math.floor(Math.random() * params.sides);
      return { content: [{ type: "text", text: String(value) }] };
    },
  });

  pi.registerCommand("roll", { handler: async (args, ctx) => { /* ... */ } });

  pi.on("before_provider_request", async (event, ctx) => { /* mutate payload */ });
  pi.on("session_start", async (_event, ctx) => {
    await ctx.ui.notify("hello", "info");
  });
}
```

`pi.on(event, handler)` accepts the dispatched event names (see
[Hooks](#hooks)); a non-string or empty name is a load-time `TypeError`. A
string that is not in the dispatch registry still registers (so an extension
built against a newer SDK loads), with a one-time `console.warn` — the handler
then never fires. Custom events use `pi.events.on` instead.

## The `pi` API

| Method | Purpose |
|---|---|
| `registerTool` | add a model-facing tool (`defaultActive`, `exposure`) |
| `registerCommand` | add a slash command, optionally with flags |
| `registerMode` | add a session mode, enterable with `/mode <label>`. The definition is data: `prompt` is a **string**, not a function (see [`builtins.md`](builtins.md#define-your-own-evidence-mode)) |
| `registerMessageRenderer` / `registerEntryRenderer` / `registerMarkdownTransformer` | customize transcript rendering |
| `registerProvider` / `registerVirtualModel` | add or route models (see [`providers.md`](providers.md#virtual-models)) |
| `registerShortcut` | bind a TUI shortcut; the key grammar is the shared keymap grammar (see below) |
| `registerFlag` | add a CLI flag; listed by `pir --help-extensions`, never executed by plain `--help` |
| `registerMCPServer` | add an MCP server |
| `events.on` / `events.emit` | JS-runtime-only event bus |

### Shortcuts

`pi.registerShortcut(key, { handler, description })` contributes one global
shortcut (`handler` is required; `description` is optional). `key` accepts the
same grammar as `keybindings.json` — modifiers
`ctrl`/`control`, `alt`/`meta`/`opt`, `shift`, `super`/`cmd`/`command`/`win`
in any order, then a named key (`enter`, `esc`, `tab`, `backtab`, `space`,
`backspace`, `delete`, `insert`, `home`, `end`, `pageUp`/`pgup`,
`pageDown`/`pgdn`, the arrows), `f1`–`f12`, a single character, or the literal
`+`. Modifier and key names are case-insensitive; `clear` and repeated
modifiers are rejected with a warning and the registration is skipped. The
chord is canonicalized once (modifier order `ctrl+alt+shift+super+key`,
aliases folded) and the registration gets the stable id
`plugin:<owner>:<canonical-key>` (`owner` is the plugin path, or the
extension's own source path for a JS registration).

Registration rules:

- A chord that is a built-in default is **reserved**: the plugin registration
  is skipped with a warning so a plugin cannot take `ctrl+o` or `enter` from
  the TUI.
- The same chord registered by two plugins warns; the later registration wins
  (upstream `getShortcuts`), and the displaced id stops resolving.
- The id, not the chord string, is what dispatches: the key router resolves
  the live keymap to an id, then calls the owning native or JS backend with
  that id. A user rebind therefore moves the handler without touching the
  registration.

User overrides compose with built-ins through the normal layers: for the same
id the user layer wins over the built-in default, which wins over a plugin
contribution, and a same-scope chord collision is won by the higher layer
(the loser is reported as shadowed). A `settings.json` `keybindings` entry
keyed by the plugin id rebinds it
(`"plugin:<owner>:ctrl+shift+k": "f7"`), and an explicit `[]` disables it.
Because the id embeds the canonical registered key, a plugin that changes its
`key` gets a new id. `/reload` re-executes extensions, so registrations are
re-collected (generation-tagged), re-layered over the user bindings and
swapped into the live map atomically; `/keys` lists plugin ids with their
`plugin` source, and `/keys check` reports shadowed bindings.

`pi.events` is separate from the native Rust event service: JS emissions do not
reach native subscribers and vice versa.

## The `ctx` API

- `ctx.model`, `ctx.thinkingLevel`, `ctx.hasUI`, `ctx.isProjectTrusted()`.
- `ctx.ui.*` — `select` / `confirm` / `input` / `editor` dialogs (optional
  request-level `timeout`; `opts.signal` is NOT supported — a dialog stays open
  until it times out and the prelude warns once when a caller passes one),
  `notify`, `setTitle`, `setWidget`, `setStatus`,
  `getEditorText`, `setEditorText`, `setFooter`, `setHeader`, `setTheme`,
  `onTerminalInput`, `custom` overlays.
- `ctx.newSession` / `fork` / `navigateTree` / `switchSession` / `reload` /
  `waitForIdle`.
- `ctx.executeTool(name, params, { background: true })` — a nested,
  depth-capped tool call. With `background`, the awaited envelope is a
  placeholder carrying the call id; the real result arrives later as a
  `tool_result` event with the same `toolCallId`.
- `ctx.compact(options)`, `ctx.abort()`.
- `ctx.sessionManager` — scalar getters (`getSessionId`, `getSessionPath`,
  `getCwd`, `getLeafId`, `getHeader`, `getLabel`, `getSessionDir`) are cheap;
  collection getters (`getEntries`, `getTree`, `getBranch`, `getSessions`, …)
  parse the full snapshot, cached by session fingerprint.

`setEditorComponent` is bookkeeping-only: pir's editor is a native Rust
component with no byte-level editor factory seam.

## Hooks

Hooks receive `(event, ctx)` and run in registration order. The host has two
faces — JS (`pi.on`) and native Rust plugins — and most events are delivered to
both. The capabilities are:

- **O** observe, **M** mutate payload in place, **T** transform the result the
  host applies, **B** block/cancel, **R** replace the request payload.

Common events, grouped:

| Area | Events |
|---|---|
| Session lifecycle | `session_start`, `session_info_changed`, `session_before_switch`, `session_before_fork`, `session_before_compact`, `session_compact`, `session_compact_failed`, `session_shutdown`, `session_before_tree`, `session_tree` |
| Context and prompt | `context`, `context_with_system`, `before_agent_start`, `input`, `before_provider_request`, `before_provider_headers`, `after_provider_response`, `provider_stream_event`, `cache_warming_decision` |
| Agent and turn | `agent_start`, `agent_end`, `agent_before_settle`, `agent_settled`, `turn_start`, `turn_end`, `message_start`, `message_update`, `message_end` |
| Tools | `tool_execution_start`, `tool_execution_update`, `tool_execution_end`, `tool_call`, `tool_result`, `user_bash` |
| Models and UI | `model_select`, `thinking_level_select`, `terminal_input`, `ui_prompt_start`, `ui_prompt_end` |
| Session bridge | `queue_update`, `compaction_start`, `compaction_end`, `auto_retry_start`, `auto_retry_end`, `bash_execution_update`, `background_tool_end` |
| Resources | `project_trust`, `resources_discover`, `mcp_servers_change` |
| Synthetic (pir routes upstream's `AgentSessionEvent` names to `pi.on` too) | `entry_appended`, `thinking_level_changed`, `history_trimmed`, `summarization_retry_scheduled`, `summarization_retry_attempt_start`, `summarization_retry_finished`, `run_failed`, `provider:refreshModels` |
| Native-only (headless projection of `ctx.ui.*`; no upstream `on` counterpart) | `status`, `extension_ui_request` |

`pi.on("status", …)` / `pi.on("extension_ui_request", …)` are accepted for
native plugins; on the JS face they describe notifications the runtime itself
produced, so a JS handler there sees nothing.

Delivery limits:

- `SessionEvent` bridge: one ordered queue per session (64 entries; overflow
  drops the newest, dispatch capped at 10 s).
- `message_update`: a separate bounded queue per face (16 deltas); a failed
  dispatch is logged and skipped.
- `ui_prompt_start` / `ui_prompt_end` are per-face and once per dialog on the
  owning face.
- `before_agent_start` uses a shorter budget (default 10 s); on expiry the run
  proceeds with a warning and the reply is discarded.

The full event matrix, exact capabilities, and the intentional deviations from
upstream are machine-checked by `tests/hook_coverage.rs` and documented in
[`hooks.md`](hooks.md).

## Code Mode

The `codemode` builtin gives the model a sandboxed QuickJS script whose only
bridge is `await executeTool(name, params)`. The nested call goes through the
same hooks, scheduler, mutation locks, abort signal, and depth cap as a normal
tool call.

- Runs in a `pir __codemode-worker` child process by default (crash isolation);
  `PIR_CODEMODE_WORKER=0` uses a thread.
- Limits: `PIR_CODEMODE_TIMEOUT_MS`, `PIR_CODEMODE_MAX_OUTPUT_CHARS`,
  `PIR_CODEMODE_MAX_OUTPUT_ITEMS`, and `codemode.sandboxMemoryMb` (default
  128 MiB, `PIR_CODEMODE_MEMORY_MB`, `0` = no cap).
- Upstream helper globals (`ALL_TOOLS`, `searchTools()`, `describeTool()`,
  `store()`, `load()`) are not exposed yet.
- `pi.registerProvider` also registers classifier and image models
  (`openrouter-chat-images` for OpenRouter's chat-completions image models,
  `openrouter-images` for its dedicated `POST /images` endpoint,
  `typesafe-system-one`, `openai-decisions`,
  `cloudflare-workers-ai-system-one`); `models.generateImages` /
  `models.classify` are callable from extensions. The two OpenRouter image
  APIs were split in upstream v1.8.0 — a saved catalog written before the
  split is migrated to `openrouter-chat-images` on load.

## Resource limits

Extensions share one QuickJS runtime. pir caps resources so a runaway extension
fails its own call instead of taking down the host:

| Setting (`extensionLimits`) | Env override | Default | Meaning |
|---|---|---|---|
| `memoryMb` | `PI_EXT_MEMORY_MB` | 128 MiB | QuickJS heap cap; `0` disables |
| `stackMb` | `PI_EXT_STACK_MB` | 16 MiB | JS stack; values above 16 clamp to 16 |
| `gcThresholdMb` | `PI_EXT_GC_THRESHOLD_MB` | QuickJS default | GC threshold |
| `callTimeoutMs` | `PI_EXT_CALL_TIMEOUT_MS` | 30000 | Per-call timeout of event dispatch and tool execution |
| `hookTimeoutMs` | `PI_EXT_HOOK_TIMEOUT_MS` | 1800000 | Timeout of reserved-prefix hook calls |
| `beforeAgentStartTimeoutMs` | `PI_EXT_BEFORE_AGENT_START_TIMEOUT_MS` | 10000 | `before_agent_start` budget; a timed-out dispatch is abandoned and the run proceeds |

**Global scope only.** The engine reads `<agentDir>/settings.json` plus
`PI_EXT_*`; a project `.pi/settings.json` can never loosen these limits, trusted
or not. Limits are re-applied on `/reload`. `pir js` is the exception: it uses
`PIR_JS_MEMORY_MB` and does not read `extensionLimits`.

A runaway handler cannot hold the host: per-call timeouts abort JS execution,
background promise continuations are preempted ~100 ms after a host command is
queued, and `/reload` releases child processes, worker threads, in-flight
fetches, servers, sockets, watchers, and file descriptors from the discarded
generation.

## Native-first precedence

When both a Rust builtin and the JS package are on the load plan for
`subagent`, `mcp`, `codemode`, `tool-search`, `todo`, or `context-mode`, the JS
entry is dropped and only the Rust implementation runs. `tool-repair` and
`phone` have single-face rules for the same reason: two copies would
double-apply. `PIR_PREFER_NATIVE=0` restores upstream first-wins behavior for
the six full-port pairs.

`@malinamnam/pi-phone` is installed and listed but **skipped by default**: it
starts a local web server and costs ~14 MB of QuickJS heap per startup. Opt in
with `defaultDisabledPackagesEnabled: true` in **global** settings, or name the
package explicitly with `-e`.

## Debugging

- `PI_TIMING=1` logs one `pir-timing: <phase>: <ms>ms` line per startup phase
  to stderr.
- `PIR_EXT_BYTECODE=0` forces shims through the source path instead of the
  embedded ahead-of-time bytecode blob — use it while editing a shim.
- `PIR_EXT_SHIM_SRC=1` reads virtual shim source from the checkout; combine
  with `PIR_EXT_BYTECODE=0` for the edit loop.
- `PIR_EXT_BYTECODE_CACHE=0` disables the on-disk transpiled-module cache.
  Sources below 1 KiB skip it entirely: a blob is ~2x its source, so a tiny
  module is cheaper to recompile than to reload.
- `PIR_EXT_WARM=0` disables the install-time warm pass (`pir install` /
  `pir update` compile the package's modules ahead of the next start).
- `/reload` re-executes extensions after removing old tools and renderers.

The internals — native bridge, bytecode cache, module resolution, queue bounds —
live in `crates/pir-core/src/extensions/` and `crates/pir-js-runtime/`.

## See also

- [`customization.md`](customization.md) — skills, prompt templates, packages.
- [`providers.md`](providers.md) — custom providers and virtual models.
- [`builtins.md`](builtins.md) — the native ports.
- [`sdk.md`](sdk.md) — embedding the agent in Rust.
