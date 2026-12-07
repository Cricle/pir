# Rustdoc 门禁

文档正确性如何被强制执行、目前启用了什么，以及要收紧它需要满足什么
条件。

## 已启用的内容

`crates/pir-core/src/lib.rs` 携带一条 lint：

```rust
#![warn(rustdoc::broken_intra_doc_links)]
```

引擎在文档注释中有数千个 ``[`crate::...`]`` 引用
（模块头、类型文档、阶段注释）。没有这条 lint，重命名或
移动类型会让每个引用在渲染后的文档中静默悬空 ——
损坏的链接会渲染为纯文本，因此不会有任何失败，文档会悄悄
腐烂。

它是 `warn`，不是 `deny`。

## 为什么是 `warn` 而非 `deny`

该检查尚未在 CI 中端到端演练过。`lint` job
（`.github/workflows/ci.yml`）运行 `cargo fmt`、`clippy --all-targets
--all-features`、SDK no-default 矩阵、doctests 与离线示例 ——
但没有 `cargo doc`。

这很重要，因为 doctests 与 rustdoc 链接是不同的检查：

- `cargo test --doc` 编译并运行围栏示例。
- `rustdoc::broken_intra_doc_links` 只在*渲染*文档时触发，即在
  `cargo doc` 下。

一棵树可以通过 doctests 却仍携带数百个悬空链接。
在 `cargo doc` 运行变绿并接入 CI 之前，`deny` 会把任何
既有链接同时变成每个贡献者的构建破坏。

## 收紧它

两步，按顺序：

1. 本地运行 `cargo doc -p pir-core --no-deps`（Windows 上的 GNU 工具链，
   或 ubuntu CI runner），清除报告的链接。
2. 向 `lint` job 添加 `cargo doc --workspace --no-deps` 步骤，然后将
   该属性翻转为 `deny`。

只有在步骤 2 变绿之后，属性变更才是安全的。

## 相关

- [`extensions.md`](../extensions.md) —— 扩展作者阅读的 `pi`/`ctx` 文档
  表面。
- [`sdk.md`](../sdk.md) —— 有文档的 embedding 表面；这是外部消费者最关心
  文档链接的 API。
- [`architecture.md`](../architecture.md) —— crate 拆分，它决定
  文档注释在物理上位于何处。
