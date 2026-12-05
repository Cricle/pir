# pir 的 PGO（profile-guided optimization）

PGO 是一种**可选的单引擎加速**：它用代表性工作负载的执行计数重新编译
同一份源码，使 LLVM 与 GCC 能用真实分支频率来布局分支、内联与传播常量。
默认 `cargo build` 不变；下面每个产物都位于
`target/pgo/` 下，`.gitignore` 已排除该路径（`/target/`）。

收集两个独立的 profile，因为 `pir` 是一个进程内两个编译器
的输出：

| Part | 编译器 | 插桩 | Profile 文件 | 使用 |
|---|---|---|---|---|
| QuickJS C 运行时（`rquickjs-sys`：`quickjs.c`、`libregexp.c`、`dtoa.c`、`libunicode.c`）、捆绑的 SQLite | MinGW GCC | `-fprofile-generate=<dir>` | `.gcda`（gcov） | `-fprofile-use=<dir>` |
| Rust 宿主与 crates（`pir`、`pir-node`、`pir-sdk`、tokio、serde、…） | rustc/LLVM | `-Cprofile-generate=<dir>` | `.profraw`（LLVM instrprof） | `-Cprofile-use=<merged.profdata>` |

两种格式不可互换：`llvm-profdata` 无法读取 gcov 数据，
GCC 也无法读取 `.profraw`。流水线只合并 Rust 侧（`-Cprofile-use` 要求单个
`.profdata`）；GCC 就地读取其目录
并在多次工作负载运行间累积计数。

## 文件

| 路径 | 用途 |
|---|---|
| `scripts/pgo/pgo.sh` | Git Bash 流水线：stage0..stage4、dry-run、逐阶段选择 |
| `scripts/pgo/pgo.ps1` | Windows PowerShell 5.1 等价物 |
| `scripts/pgo/workload.js` | 无依赖的 JS 训练工作负载（在 `pir js` 与 Node 上运行） |
| `scripts/pgo/compare.sh` | A/B：普通 `release-fast` 对比 PGO 二进制，基于 `tests/perf_parity` |
| `scripts/pgo/build-pgo.ps1` | 较旧的探索性辅助脚本；保留是因为它的 rustc 自检 |

> 仓库忽略 `*.js`（通常禁止 Node 产物）。训练工作负载刻意是一个 `.js` 文件，
> 以便在 `pir js` 上以 Node 语义运行；落地该目录时，显式添加它：
> `git add -f scripts/pgo/workload.js`。其他文件正常跟踪。

产物（绝不提交）：

```
target/pgo/
  rust-prof/                  # *.profraw from the instrumented runs
  c-prof/                     # GCC .gcda tree (mirrors the object paths)
  product/release-fast/pir.exe # instrumented first, then profile-use
  out/
    workload-*.log            # one log per training run
    merged.profdata           # Rust profile, merged by llvm-profdata
    pir-pgo.exe               # stable copy of the profile-use binary
    profile-manifest.txt      # toolchain/CPU/commit/flags/hashes
    agent/                    # PIR_AGENT_DIR for the runs
  ab/                         # compare.sh logs and ratio table
  baseline/                   # compare.sh baseline target dir (no PGO)
```

## 快速开始

Git Bash：

```bash
scripts/pgo/pgo.sh --dry-run            # print every command and env var
scripts/pgo/pgo.sh                      # stage0..stage4
scripts/pgo/compare.sh                  # baseline vs PGO, 51-op ratio table
```

PowerShell：

```powershell
.\scripts\pgo\pgo.ps1 -DryRun
.\scripts\pgo\pgo.ps1 -Stage all
```

调试时可单独重跑某个阶段（`scripts/pgo/pgo.sh stage2`、
`.\scripts\pgo\pgo.ps1 -Stage stage2`）。阶段 2 与 3 假定阶段 1 已
产出 `target/pgo/product/release-fast/pir.exe`。

流水线旋钮（两个脚本）：

| 变量 / 开关 | 默认值 | 作用 |
|---|---|---|
| `PIR_PGO_TOOLCHAIN` / `-Toolchain` | `stable-x86_64-pc-windows-gnu` | rustup 工具链与 target |
| `PIR_PGO_RUNS` / `-Runs` | `3` | 阶段 2 中工作负载的重复次数 |
| `PIR_PGO_WORKLOAD_MS` / `-WorkloadMs` | `3000` | 每次工作负载运行的最短墙钟时间 |
| `PIR_PGO_EXTRA_JS` | unset | 可选的额外 JS 入口（真实插件 fixture），在阶段 2 运行一次 |
| `PIR_PGO_PROFILER_RT` / `-ProfilerRuntime` | unset | 用于 windows-gnu 的 `libprofiler_rt.a` |
| `PIR_PGO_EXTRA_RUSTFLAGS` | unset | 阶段 1 与 4 的额外 linker/codegen 标志 |
| `PIR_PGO_SKIP_RUST=1` / `-SkipRust` | off | 仅 C 的 PGO |
| `PIR_PGO_SKIP_C=1` / `-SkipC` | off | 仅 Rust 的 PGO |
| `PIR_PGO_KEEP_PRODUCT=1` / `-KeepProduct` | off | 跨 stage0 保留 `product/` |
| `MINGW_BIN` / `-MingwBin` | `../tools/mingw/mingw64/bin` | MinGW GCC 目录 |

## 阶段

### stage0 — 清理

删除 `target/pgo/{rust-prof,c-prof,out}`（以及 `product/`，除非
`PIR_PGO_KEEP_PRODUCT=1`）并重建输出/agent 目录。profile
丢弃的成本很低，而过期计数比没有计数更糟。

### stage1 — 插桩构建

精确构建命令（两个脚本中相同）：

```text
cargo +stable-x86_64-pc-windows-gnu build \
  --profile release-fast --bin pir --features extensions
```

刻意使用 `release-fast`（继承 release：opt-level 3、`strip`、无 fat LTO、16 个 CGU）：
PGO 迭代保持在分钟级，而不是发布用的 `release` profile 的串行 fat-LTO 链接。
不要为此流水线更改 `Cargo.toml` 或 `release`/`release-spill` profile；环境变量
完成工作。

阶段 1 的环境：

| 变量 | 值 / 原因 |
|---|---|
| `RUSTFLAGS` | `-Cprofile-generate=<abs>/target/pgo/rust-prof -Cllvm-args=-pgo-warn-missing-function`，在 windows-gnu 上再加 `-Clink-arg=-L<gcov dir> -Clink-arg=-lgcov` |
| `RUSTC_BOOTSTRAP` | 仅在使用 `-Zno-profiler-runtime` 配自定义 `libprofiler_rt.a` 时为 `1` |
| `CFLAGS` | `-fprofile-generate=<abs>/target/pgo/c-prof -O3` |
| `CFLAGS_x86_64_pc_windows_gnu` | 与 `CFLAGS` 相同（见“CFLAGS 覆盖”） |
| `CFLAGS_x86_64-pc-windows-gnu` | 相同，通过 `env` 传入，因为 bash 无法导出含 `-` 的名称 |
| `LDFLAGS` | `-fprofile-generate=<abs>/target/pgo/c-prof`（文档/兼容用途；见链接说明） |
| `CARGO_TARGET_DIR` | `<abs>/target/pgo/product` |

在 windows-gnu 上，GCC 运行时必须链接进最终的 Rust 二进制：
插桩后的 C 对象引用 `__gcov_*`，而执行最终链接的是 rustc（rust-lld），不是 gcc。
脚本自己添加 `-Clink-arg=-L<gcc lib dir>` 与
`-Clink-arg=-lgcov`。`LDFLAGS` 仍被导出，因为其他 C 构建
脚本可能读取它，但 `cc` 1.4 不会用它做最终链接。

**CFLAGS 覆盖（重要）。** `rquickjs-sys` 的 `build.rs` 在 Windows 上覆盖进程
`CFLAGS`（在调用
`cc` 前设为 `-DWIN32_LEAN_AND_MEAN -std=c11`）。因此普通 `CFLAGS=...` 永远到达不了 QuickJS 编译。`cc`
还会最后读取 target 特定的 `CFLAGS_<target>`，而该名称能存活下来。
两个脚本正是为此设置 `CFLAGS_x86_64_pc_windows_gnu`（以及通过
`env` 设置带连字符的形式）。如果阶段 2 报告零 `.gcda`，先检查这一点。

### stage2 — 工作负载

运行 `scripts/pgo/workload.js` `PIR_PGO_RUNS` 次（默认 **3**），每次至少
`PIR_PGO_WORKLOAD_MS`（默认 **3000 ms**，自适应轮次）：

| 阶段 | 约预算 | 覆盖 |
|---|---:|---|
| json | 480 ms | 小/深/400 行载荷的 `JSON.stringify/parse` |
| object | 480 ms | 属性读/写、类方法、闭包、数组、`Map`/`Set`、`EventEmitter.emit` |
| string | 360 ms | 长 UTF-8 文本上的拼接、`slice`、`split`、正则 `match`/`replace` |
| fs | 360 ms | `readFileSync` 4 KiB/64 KiB、`statSync`、`readdirSync`、周期性 `writeFileSync` |
| crypto | 360 ms | SHA-256 64 KiB、HMAC、`randomBytes`、`randomUUID`、周期性 PBKDF2 |
| zlib | 360 ms | deflate/inflate 64 KiB、gzip/gunzip |
| sqlite | 360 ms | `node:sqlite`/`sqlite` 内存内 `DatabaseSync`：预编译 insert/select/get/delete |
| url + path | 210 ms | `URL`、`URLSearchParams`、遗留 `url.parse/format/resolve`、`path.*` |
| plugin-surface | 120 ms | tool descriptor 注册、异步 tool 主体形态 |
| stream | async | 32 × `Readable → Transform → Writable` 流水线 |
| plugin-async | async | 200 次被 await 的 tool 执行，返回 content blocks |

每次运行打印 `PGO_PHASE …` 行，并以一行 `PGO_WORKLOAD_OK` 结束；
若某次运行缺少它，或没有出现 `.profraw`/`.gcda`，阶段 2 失败。
最终摘要列出实际触及的模块。

训练运行使用位于
`target/pgo/out/` 下的全新 `PIR_AGENT_DIR` 与 `PIR_PGO_TMP`，因此它们从不读写 `~/.pi`。

**插件加载。** 仓库没有独立磁盘上的插件 fixture：
测试从内联 Rust 字符串构建 extension 条目，并通过 Rust extension API 加载，
而 `pir js` 在无 provider 时无法访问该 API。因此阶段 2 用真实 JS 执行（`pir js`）训练，
其中包含插件形态的注册/异步 tool 阶段。如果你有真实的
入口文件，设置 `PIR_PGO_EXTRA_JS=<path>`，阶段 2 会在同一插桩二进制下运行它一次，
将其计数加入两个 profile。

### stage3 — 合并

Rust：

```bash
PROFDATA="$(rustup run stable-x86_64-pc-windows-gnu rustc --print sysroot)/lib/rustlib/x86_64-pc-windows-gnu/bin/llvm-profdata.exe"
"$PROFDATA" merge -o target/pgo/out/merged.profdata target/pgo/rust-prof/*.profraw
"$PROFDATA" show --detailed-summary target/pgo/out/merged.profdata
```

该工具必须与 rustc 的 LLVM 匹配（本树：rustc 1.99.1 / LLVM 23.1.1）。它
随此处的 GNU 工具链提供；否则运行
`rustup component add llvm-tools-x86_64-pc-windows-gnu`。阶段 3 在零
输入或空输出时失败。

C：无需合并。GCC 跨运行累积到相同的 `.gcda` 文件，
`-fprofile-use=<c-prof>` 读取该目录。`gcov-tool` 仅在其存在时用于
打印版本。

**为什么阶段 1 与 4 共享 `CARGO_TARGET_DIR`。** GCC 从*对象文件的绝对路径*推导 `.gcda` 路径
（`c-prof/` 下的树镜像它）。
在不同 target 目录编译插桩对象与 profile-use 对象
会改变 `OUT_DIR` 哈希，GCC 会静默查找不同名称，
发出 `-Wmissing-profile`。将两个构建都保持在
`target/pgo/product` 也保持普通 `target/` 不受影响。出于同一原因，更改
checkout 路径会使 C profile 失效。

### stage4 — profile-use 构建

```text
RUSTFLAGS="-Cprofile-use=<abs>/target/pgo/out/merged.profdata -Cllvm-args=-pgo-warn-missing-function"
CFLAGS="-fprofile-use=<abs>/target/pgo/c-prof -fprofile-correction -O3"
CFLAGS_x86_64_pc_windows_gnu=<same>
CARGO_TARGET_DIR=<abs>/target/pgo/product
cargo +stable-x86_64-pc-windows-gnu build --profile release-fast --bin pir --features extensions
```

`-fprofile-correction` 容忍无法精确合并的计数器（例如
不同的分支线程调度）。结果被复制到
`target/pgo/out/pir-pgo.exe`，并在其旁边写入一份 manifest。`product/` 中的
插桩二进制被替换；要再次训练需重跑阶段 1。

## 工具链注意事项（在新机器上运行前阅读）

- **windows-gnu 没有 `libprofiler_builtins`。** 自带的 rustup GNU target
  提供 LLVM profile *reader*（`llvm-profdata`）但不提供 profile
  *runtime*。于是 `-Cprofile-generate` 失败，报
  `error[E0463]: can't find crate for profiler_builtins`。选项：
  1. 用自带 `profiler_builtins` 的 MSVC 运行流水线：
     `PIR_PGO_TOOLCHAIN=stable-x86_64-pc-windows-msvc PIR_PGO_SKIP_C=1 scripts/pgo/pgo.sh`。
     `cl.exe` 没有 GCC 的 `-fprofile-generate`，因此只 profile Rust。
  2. 留在 GNU 并传入 `PIR_PGO_PROFILER_RT=C:/path/libprofiler_rt.a`
     （PowerShell 中为 `-ProfilerRuntime`），为
     这一确切的 rustc/target 从 `compiler-builtins` 构建。脚本会添加 `-Zno-profiler-runtime` 并设置
     `RUSTC_BOOTSTRAP=1`。
  3. 仅 C 训练：`PIR_PGO_SKIP_RUST=1` / `-SkipRust`。Rust 运行
     不 profile，QuickJS 保持其 gcov profile。
- **无 Windows SDK 的 MSVC。** 此 checkout 的默认 MSVC 工具链
  本地不完整（缺少 `kernel32.lib`），这就是此处默认为
  `stable-x86_64-pc-windows-gnu` 加 MinGW GCC 的原因。在有 VS
  Build Tools + Windows SDK 的 foreman 机器上，MSVC 是*对 Rust 而言*更简单的路线；C/QuickJS
  PGO 仍需要 GNU 路线。
- **MinGW GCC。** 训练与使用使用相同的 GCC 主版本（
  profile 格式与版本相关）。本地树使用来自
  `../tools/mingw/mingw64/bin` 的 GCC 16.2.0。阶段
  2 也要将该 `bin` 目录保留在 `PATH` 上：`libgcov`/`libgcc_s_seh` DLL 必须在运行时解析。
- **llvm-profdata 版本。** 与 rustc 的 LLVM 不匹配会拒绝或
  误读 `.profraw`。脚本会在 manifest 中打印两个版本。
  MSVC 也需要该组件：`rustup component add llvm-tools-x86_64-pc-windows-msvc`。
- **链接器回退。** 如果 rust-lld 无法解析 GCC 运行时符号，通过
  `PIR_PGO_EXTRA_RUSTFLAGS`（应用于阶段 1 与 4）添加额外标志，
  例如 `-Clink-arg=-lmingwex -Clink-arg=-lgcc`，并重跑阶段 1。
- **CPU/型号。** LLVM PGO 数据包含分支/调用计数，而非 CPU 型号，
  但调优仍只对产生工作负载的机器类别有意义（缓存大小与分支行为会改变
  哪些路径是热的）。在目标机器类别上重新生成；绝不要发布在不同 CPU 族或编译器上构建的
  profile。

## Profile 有效性

一个 profile 绑定到**以下全部**；任何变化都会使它失效：

- rustc 版本、target triple、LLVM 版本（`llvm-profdata` 必须匹配）；
- GCC 版本（gcov 格式）；
- 源码提交与 crate feature 集（`--features extensions`）；
- codegen 标志：profile（`release-fast`）、`opt-level`、`lto`、`codegen-units`、
  panic/abort 设置、RUSTFLAGS；
- C 半部分的 checkout 路径与 `CARGO_TARGET_DIR`（对象路径
  编码在 `.gcda` 名称中）；
- 工作负载组合：只在微基准上训练的 profile 可能使其从未见过的
  插件路径变慢（`-pgo-warn-missing-function` 会列出它们）。

`target/pgo/out/profile-manifest.txt` 中的 manifest 记录提交、
脏状态、CPU、编译器/LLVM 版本、两套标志、工作负载运行次数、文件
计数以及 PGO 二进制哈希。升级 rustc 或 GCC 意味着重跑 stage0。

**不要**提交 `.profraw`、`.profdata` 或 `.gcda`；它们很大、
机器相关，且没有确切工具链就毫无用处。`target/pgo/` 已
由 `.gitignore` 忽略。

## 预期收益与限制

PGO 通常为字节码解释器加宿主桥带来 **5–20%** 的收益：

- **更高（约 10–25%）**：QuickJS dispatch/opcode 循环、JSON
  stringify/parse、regexp 匹配、属性/atoms、zlib/crypto 内层循环 ——
  分支布局与内联在工作负载耗时最多的位置改善。
- **较小（2–8%）**：受 syscall/FFI 约束的工作（`fs` 读取、SQLite 调用），
  其时间不在我们的代码中；PGO 无法移除内核或分配器。
- **中性或噪声**：进程启动、冷错误路径、很少执行的
  shim 代码；二进制大小的轻微变化在任一方向都属正常。
- `release-fast`（无 fat LTO）是发布用 `release` profile
  （fat LTO、1 CGU）的代理。PGO 收益与代码布局在 LTO 后可能不同；在发布决策前
  用发布 profile 单独验证候选。

PGO 不是 JIT：它不会移除解释器 dispatch，也不会添加内联缓存。
它还受工作负载影响；不具代表性的训练组合可能使某些
操作变慢。把 A/B 表当作决策依据，而不是流水线的
退出码。

## A/B：普通 `release-fast` vs PGO

`scripts/pgo/compare.sh` 在同一机器上对同一被忽略测试运行两次：

```text
cargo +stable-x86_64-pc-windows-gnu test --profile release-fast \
  --features extensions --test perf_parity -- --ignored --nocapture
```

- baseline：`target/pgo/baseline`，profile 标志清空；
- PGO：`target/pgo/product`，`-Cprofile-use` + `-fprofile-use`，使 cargo 复用
  阶段 4 二进制（`CARGO_BIN_EXE_pir` 指向它）；
- 两者：`PIR_PERF_RUNS=3`（harness 对每个操作取三次运行的最小值）、`PIR_PERF_THRESHOLD=0`（仅报告）、`PIR_PERF_ONLY` 透传。

`tests/perf_parity` 对真实 Node 测量 51 个操作，打印
`pir ns/op`、`node ns/op`、`pir/node`。`compare.sh` 连接两次运行并
打印逐操作绝对时间加上 `speedup = baseline pir ns / PGO pir
ns`、几何平均，以及改善/回退计数。它还显示每次运行的
`pir/node` 比率，使 node 漂移可见。几何平均门禁是可选的：
`PIR_PGO_AB_MIN_SPEEDUP=1.05`。

可用测量的规则：

- 同一台机器、交流电供电、无其他高 CPU 工作、固定性能计划；
- 若手动运行 baseline/PGO 则交替进行；`compare.sh` 为每侧使用
  隔离目录，但仍期望机器安静；
- 看分布，而不是单个操作：±2–3% 是噪声，局限于 I/O 操作的
  回退通常是布局噪声；
- 绝不要将 PGO 数字与过期 profile 或不同编译器比较。

用环境变量手动 A/B：

```bash
# baseline
CARGO_TARGET_DIR=target/pgo/baseline PIR_PERF_RUNS=3 PIR_PERF_ONLY=crypto \
  cargo +stable-x86_64-pc-windows-gnu test --profile release-fast \
  --features extensions --test perf_parity -- --ignored --nocapture
# PGO (same flags as stage4); R=Windows path so native rustc sees it
R=$(cygpath -m "$PWD")
RUSTFLAGS="-Cprofile-use=$R/target/pgo/out/merged.profdata -Cllvm-args=-pgo-warn-missing-function" \
CFLAGS="-fprofile-use=$R/target/pgo/c-prof -fprofile-correction -O3" \
CFLAGS_x86_64_pc_windows_gnu="$CFLAGS" \
CARGO_TARGET_DIR=target/pgo/product PIR_PERF_RUNS=3 \
  cargo +stable-x86_64-pc-windows-gnu test --profile release-fast \
  --features extensions --test perf_parity -- --ignored --nocapture
```

## 故障排查

| 症状 | 原因 / 修复 |
|---|---|
| `error[E0463]: can't find crate for profiler_builtins` | GNU target 缺少 runtime。使用 MSVC、`PIR_PGO_PROFILER_RT` 或 `PIR_PGO_SKIP_RUST=1`。 |
| `rust-lld: undefined symbol: __gcov_*` | `libgcov` 未链接。确保找到 MinGW GCC 并重跑阶段 1；C profiling 开启时脚本会添加 `-lgcov`。 |
| 零 `.gcda` | `CFLAGS` 被 `rquickjs-sys` 覆盖；必须设置 `CFLAGS_x86_64_pc_windows_gnu`（脚本会这样做）。还要检查进程是否正常退出（gcov 在退出时转储）。 |
| 阶段 4 出现 `-Wmissing-profile` | C 对象落到了与训练不同的路径。保持阶段 1 与 4 的 `CARGO_TARGET_DIR` 相同，不要移动 checkout。 |
| 零 `.profraw` | 插桩二进制不是实际执行的那个，或它崩溃了。检查 `target/pgo/out/workload-*.log`；阶段 2 会显式失败。 |
| `llvm-profdata` 版本不匹配 | 为同一 rustup 工具链安装 `llvm-tools-<target>`，或使用脚本选取的 sysroot 副本。 |
| 工作负载失败 `< 3000 ms` | 某个阶段抛错或提前退出；日志会指名该阶段。先修复错误再增加 `PIR_PGO_WORKLOAD_MS`。 |
| PGO 更慢 | 复查工作负载代表性以及 profile 是否在当前源码之前生成；在安静机器上重跑 `compare.sh`。 |
| 仓库路径含空格 | `RUSTFLAGS`/`CFLAGS` 以空白分隔，因此含空格的 profile 路径无法表达。将 checkout 移到无空格路径（脚本会快速失败）。 |

## 非目标

- 不改动 Cargo profile、feature、asset、test 或 `src/`：该流水线是
  外部的，通过删除 `target/pgo/` 即可回退。
- 不做 BOLT/LTO 调优、无跨机器 profile 可移植性、不提交
  profile。
- 不改变插件 API：扩展加载与以前完全一致；PGO 只
  改变生成的代码。
